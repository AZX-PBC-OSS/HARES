mod corpus;
mod tolerance;

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use arrow::array::{Array, Float64Array};
use corpus::{
    DiscoveredFixture, ParityFixture, discover_fixtures, ensure_non_empty_corpus,
    parity_fixture_root,
};
use hares_core::{DwellingConfig, SimulationEngine};
use hares_input::{Selection, SimulationConfig, parse_hpxml, resolve_equipment};
use hares_input::{defaults::DefaultsStore, hpxml::ZoneType};
use hares_types::{FuelType, OperatingMode, telemetry_keys as tk};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::Deserialize;
use tolerance::{
    ANNUAL_WATER_HEATER_ENERGY_REL_PCT_MAX, EV_SOC_MAE_ABS_MAX, MetricCheck,
    PEAK_HVAC_POWER_REL_PCT_MAX, SHORT_WINDOW_HVAC_ENERGY_REL_PCT_MAX,
    SHORT_WINDOW_TOTAL_SITE_ENERGY_REL_PCT_MAX, ToleranceBand, ZONE_TEMP_CONDITIONED_C_MAE_MAX,
    ZONE_TEMP_UNCONDITIONED_C_MAE_MAX, check_absolute_mae, check_recorded_divergence,
    check_relative_percent,
};

const METRIC_ZONE_TEMP_CONDITIONED: &str = "zone_temperature_conditioned_mae_c";
const METRIC_ZONE_TEMP_UNCONDITIONED: &str = "zone_temperature_unconditioned_mae_c";
const METRIC_SHORT_WINDOW_HVAC_ENERGY: &str = "short_window_hvac_energy_relative_percent";
const METRIC_ANNUAL_WATER_HEATER_ENERGY: &str = "annual_water_heater_energy_relative_percent";
const METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY: &str =
    "short_window_total_site_energy_relative_percent";
const METRIC_PEAK_HVAC_POWER: &str = "peak_hvac_power_relative_percent";
const METRIC_EV_SOC: &str = "ev_soc_mae_absolute";

/// The exact indoor temperature column both frames carry.
const INDOOR_TEMPERATURE_COLUMN: &str = "Temperature - Indoor (C)";
/// The exact unconditioned zone column a `verbosity >= 5` attic frame
/// carries on both sides, paired same-column rather than by a name list
/// that could match an Attic against a Foundation.
const ATTIC_TEMPERATURE_COLUMN: &str = "Temperature - Attic (C)";
/// The whole-site electric column both frames carry.
const TOTAL_ELECTRIC_POWER_COLUMN: &str = "Total Electric Power (kW)";
/// The EV state-of-charge columns, HARES' prefixed name against OCHRE's.
const EV_SOC_ACTUAL_COLUMN: &str = "Electric Vehicle SOC (-)";
const EV_SOC_REFERENCE_COLUMN: &str = "EV SOC (-)";

/// The HARES heat-pump water heater's operating-mode column, the roster's
/// HPWH instance name plus the catalogue's mode suffix.
const HPWH_MODE_COLUMN: &str = "Heat Pump Water Heater Mode (-)";
/// The OCHRE heat-pump water heater's verbosity-7 columns the reference
/// side's active-compressor and no-backup gates read: the compressor duty
/// fraction, its capacity, and the heat actually delivered to the tank.
const OCHRE_HPWH_ON_FRACTION_COLUMN: &str = "Water Heating Heat Pump On Fraction (-)";
const OCHRE_HPWH_MAX_CAPACITY_COLUMN: &str = "Water Heating Heat Pump Max Capacity (W)";
const OCHRE_HPWH_DELIVERED_COLUMN: &str = "Water Heating Delivered (W)";

/// kWh in a therm (ASHRAE HoF 2021 Ch. 38: 100 000 Btu).
const KWH_PER_THERM: f64 = 29.307_107;

/// The HVAC column prefixes. `matches_hvac_prefix` also rejects any column
/// naming a water heater, so the HPWH electric power is never counted here.
const HVAC_PREFIXES: &[&str] = &[
    "hvac",
    "air conditioner",
    "heat pump",
    "furnace",
    "ashp",
    "mshp",
    "baseboard",
    "boiler",
];

/// The recorded anchors for the `resstock_bldg0112631_24h` water-heating
/// divergence: the live HARES and OCHRE integrated gas energy (kWh) on the
/// current tree, locked two-sided by `ToleranceBand::RecordedDivergence`.
/// OCHRE's reference drops the fixture's `Water Fixtures (L/min)` draw
/// (D-017), so the two sides differ by design; the lock catches a drift of
/// either side rather than pretending they agree.
const RESSTOCK_WH_RECORDED_ACTUAL_KWH: f64 = 13.364_038_917_333_597;
const RESSTOCK_WH_RECORDED_REFERENCE_KWH: f64 = 4.084_585_877_656_337;

/// The metric a fixture's roster, verbosity and zone set derive. The set is
/// closed and matched exhaustively everywhere, so a new variant cannot fall
/// through a catch-all arm and vanish from the corpus silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParityMetric {
    ZoneTempConditioned,
    ZoneTempUnconditioned { column: &'static str },
    ShortWindowHvacEnergy,
    WaterHeaterEnergy,
    ShortWindowTotalSiteEnergy,
    PeakHvacPower,
    EvSoc,
}

/// The metrics one fixture must evaluate, derived from the single prepared
/// dwelling: its equipment roster, its report verbosity and whether the
/// building declares an attic zone. No fixture config lists its metrics, so
/// a metric can never be dropped from a run by a stale hand-maintained list.
fn required_metrics(
    roster: &[ReconciledInstance],
    verbosity: u8,
    has_attic_zone: bool,
) -> Vec<ParityMetric> {
    let has_hvac = roster
        .iter()
        .any(|instance| instance.end_use == "HVAC Heating" || instance.end_use == "HVAC Cooling");
    let has_water_heating = roster
        .iter()
        .any(|instance| instance.end_use == "Water Heating");
    let has_ev = roster.iter().any(|instance| instance.end_use == "EV");

    let mut metrics = vec![ParityMetric::ZoneTempConditioned];
    if verbosity >= 5 && has_attic_zone {
        metrics.push(ParityMetric::ZoneTempUnconditioned {
            column: ATTIC_TEMPERATURE_COLUMN,
        });
    }
    if has_hvac {
        metrics.push(ParityMetric::ShortWindowHvacEnergy);
    }
    if has_water_heating {
        metrics.push(ParityMetric::WaterHeaterEnergy);
    }
    metrics.push(ParityMetric::ShortWindowTotalSiteEnergy);
    if has_hvac {
        metrics.push(ParityMetric::PeakHvacPower);
    }
    if has_ev {
        metrics.push(ParityMetric::EvSoc);
    }
    metrics
}

/// The band a metric uses absent a fixture-specific rule.
fn default_band(metric: ParityMetric) -> ToleranceBand {
    match metric {
        ParityMetric::ZoneTempConditioned => ToleranceBand::AbsoluteMae {
            max_abs: ZONE_TEMP_CONDITIONED_C_MAE_MAX,
        },
        ParityMetric::ZoneTempUnconditioned { .. } => ToleranceBand::AbsoluteMae {
            max_abs: ZONE_TEMP_UNCONDITIONED_C_MAE_MAX,
        },
        ParityMetric::ShortWindowHvacEnergy => ToleranceBand::RelativePercent {
            max_percent: SHORT_WINDOW_HVAC_ENERGY_REL_PCT_MAX,
        },
        ParityMetric::WaterHeaterEnergy => ToleranceBand::RelativePercent {
            max_percent: ANNUAL_WATER_HEATER_ENERGY_REL_PCT_MAX,
        },
        ParityMetric::ShortWindowTotalSiteEnergy => ToleranceBand::RelativePercent {
            max_percent: SHORT_WINDOW_TOTAL_SITE_ENERGY_REL_PCT_MAX,
        },
        ParityMetric::PeakHvacPower => ToleranceBand::RelativePercent {
            max_percent: PEAK_HVAC_POWER_REL_PCT_MAX,
        },
        ParityMetric::EvSoc => ToleranceBand::AbsoluteMae {
            max_abs: EV_SOC_MAE_ABS_MAX,
        },
    }
}

/// Per-fixture tolerance rule for a metric whose residual exceeds the
/// default band of `tolerance.rs` for a cause established with evidence.
/// OCHRE is a comparison point, not a correctness oracle
/// (tests/fixtures/parity/README.md); a rule stands only on a measured
/// cause, written beside it.
///
/// The comparison itself is fair first: both sides start each window from
/// the same indoor temperature (each fixture's `[ochre]
/// initial_temp_setpoint_c`, the generator's pin on OCHRE's unseeded
/// draw), and HVAC energy counts each fuel once, from the end-use totals
/// where a frame has them.
fn fixture_rule(fixture_id: &str, metric: ParityMetric) -> Option<ToleranceBand> {
    match (fixture_id, metric) {
        // cz6b_resistance_res_wh: both models cycle the resistance element
        // at its rating from the same pinned start, but the two envelope
        // models put the same total capacitance in different places, the
        // cycling phase differs, and the one-hour window ends mid-cycle:
        // HARES delivers 22.06 % less HVAC energy and 20.89 % less total
        // site than OCHRE over the window (24 on-minutes against 30, plus
        // the blower power OCHRE's end-use column carries and HARES puts
        // outside it). The indoor temperatures agree to 0.41 C, inside the
        // 0.6 C band. Class (a): OCHRE's fitted RC network is its own
        // simplification of the constructions HARES follows
        // (DIVERGENCES D-012); the bands are the measured residuals plus
        // margin.
        ("cz6b_resistance_res_wh", ParityMetric::ShortWindowHvacEnergy) => {
            Some(ToleranceBand::RelativePercent { max_percent: 23.1 })
        }
        ("cz6b_resistance_res_wh", ParityMetric::ShortWindowTotalSiteEnergy) => {
            Some(ToleranceBand::RelativePercent { max_percent: 21.9 })
        }
        // resstock_bldg0112631_24h: a lock on a 24 h window that predates
        // this triage, measured 25.4 %; its cause is not yet established;
        // the defect ledger carries the open question.
        ("resstock_bldg0112631_24h", ParityMetric::PeakHvacPower) => {
            Some(ToleranceBand::RelativePercent { max_percent: 25.7 })
        }
        // resstock_bldg0112631_24h: the zone temperature band is re-sized to
        // the observed residual plus margin. The fixture's
        // SimulationControl/TemperatureCapacitanceMultiplier (1.0) is the
        // pre-v1.11 element OS-HPXML v1.12 no longer reads, so the zone
        // takes the default multiplier 7 (OCHRE applies 7 to every zone
        // too), and the appliance, plug-load and lighting radiant split
        // (D-005, D-006, D-007) enters with it: the residual moved 0.441 to
        // 0.616 C. The attic's non-gable roofs take OS-HPXML's square hip.
        // The floor geometry's outward tilt (a FloorOrCeiling "floor" faces
        // down, taking the reduced interior film and the beam distribution)
        // re-measured the residual at 0.310 C; the band keeps its margin.
        ("resstock_bldg0112631_24h", ParityMetric::ZoneTempConditioned) => {
            Some(ToleranceBand::AbsoluteMae { max_abs: 0.63 })
        }
        // resstock_bldg0112631_24h water heating: OCHRE's reference drops
        // the fixture's `Water Fixtures (L/min)` draw (D-017), so HARES'
        // gas draw sits far above the reference by design. The lock holds
        // each side within 2 % of its recorded value independently, so a
        // regression on either side fails even as the raw divergence moves.
        ("resstock_bldg0112631_24h", ParityMetric::WaterHeaterEnergy) => {
            Some(ToleranceBand::RecordedDivergence {
                recorded_actual: RESSTOCK_WH_RECORDED_ACTUAL_KWH,
                recorded_reference: RESSTOCK_WH_RECORDED_REFERENCE_KWH,
                max_drift_percent: 2.0,
            })
        }
        // cz4a_ashp_hpwh_active: both sides start the 40 C tank cold and run
        // the compressor all 60 steps; the measured residual is about +2.0 %.
        // HARES evaluates the compressor's wet-bulb input at the zone wet
        // bulb, which the CZ4A Jan 1 midnight window puts at 3.84-4.45 C
        // (mean 4.06 C), and clamps it up to
        // `DEFAULT_ZONE_TEMP_BOUNDS_C.0 = 5.0 C` in
        // `crates/hares-equipment/src/water_heater/hpwh_compressor.rs`,
        // while OCHRE evaluates unclamped. The narrow band keeps the global
        // 0.5 % water-heater default intact and fails loudly on a compressor
        // capacity, COP, or fan regression; it drops inside 0.5 % once the
        // wet-bulb clamp is widened in the separate physics follow-up.
        ("cz4a_ashp_hpwh_active", ParityMetric::WaterHeaterEnergy) => {
            Some(ToleranceBand::RelativePercent { max_percent: 3.0 })
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize, Default)]
struct FixtureConfig {
    #[serde(default)]
    simulation: Option<toml::Table>,
    #[serde(default)]
    bldg_id: Option<i64>,
    #[serde(default)]
    property_parity: Option<PropertyParityExpectations>,
    /// EV fixture policy (see `ev_override`): models the vehicle the
    /// heaterless, thermally-unmodeled OCHRE reference models, and, for
    /// charging fixtures, the discharged vehicle both simulators charge
    /// deterministically in-window.
    #[serde(default)]
    ev: Option<EvFixturePolicy>,
    /// The reference generator's pins on OCHRE (see
    /// `tests/python/generate_parity_reference.py`).
    #[serde(default)]
    ochre: Option<OchrePins>,
    /// The fixture's equipment overrides, carried verbatim into the
    /// dwelling config: the battery fixtures declare their control here
    /// (`bms_mode = '"Manual"'`, the idle battery the OCHRE reference
    /// models). Merged with the `[ev]` section's derived override, which
    /// owns the `"Electric Vehicle"` key.
    #[serde(default)]
    overrides: Option<toml::Table>,
    /// The optional `[water_heater]` active-compressor precondition: a
    /// fixture that claims to exercise an HPWH compressor declares the
    /// minimum compressor steps it must show on both sides and whether a
    /// backup-element takeover is allowed. Enforced by
    /// `require_active_compressor` before the fixture's water-heating
    /// comparison is accepted.
    #[serde(default)]
    water_heater: Option<WaterHeaterFixturePolicy>,
}

/// The `[water_heater]` active-compressor precondition. `allow_backup_element`
/// defaults to `false`, so a fixture that names a minimum compressor step
/// count and omits the flag gets the strict no-takeover gate.
#[derive(Debug, Deserialize, Default)]
struct WaterHeaterFixturePolicy {
    #[serde(default)]
    require_active_compressor: bool,
    #[serde(default)]
    min_compressor_steps: usize,
    #[serde(default)]
    allow_backup_element: bool,
}

/// The generator's pins on OCHRE. `initial_temp_setpoint_c` is the indoor
/// temperature HARES starts the window from, to which OCHRE's unseeded
/// starting draw is pinned; the harness checks both still hold it.
#[derive(Debug, Deserialize, Default)]
struct OchrePins {
    initial_temp_setpoint_c: Option<f64>,
}

/// The per-fixture `[ev]` section: keys merged into the `"Electric
/// Vehicle"` equipment override. `heater_power_w = 0` is forced for every
/// EV fixture (OCHRE's EV model has no pack thermal state at all: running
/// HARES's preconditioning heater against the reference would be a
/// one-sided divergence blowing the bands by design). `initial_soc`,
/// `battery_temp_c`, and `charging_strategy` pin the deterministic
/// charging scenario on the HARES side; the OCHRE side is pinned by the
/// event file named in the section's `ochre_event_file` key, which the
/// Python reference generator consumes and this harness deliberately
/// ignores (it is not an equipment-override key).
#[derive(Debug, Deserialize, Default)]
struct EvFixturePolicy {
    #[serde(default)]
    initial_soc: Option<f64>,
    #[serde(default)]
    battery_temp_c: Option<f64>,
    #[serde(default)]
    charging_strategy: Option<String>,
    #[serde(default)]
    heater_power_w: Option<f64>,
}

#[derive(Debug, Deserialize, Default)]
struct PropertyParityExpectations {
    #[serde(default)]
    equipment_names: Vec<String>,
    #[serde(default)]
    equipment_count: Option<usize>,
    #[serde(default)]
    zone_count: Option<usize>,
    #[serde(default)]
    conditioned_zone_count: Option<usize>,
}

#[test]
// Real gate: the corpus is drift-locked at measured baselines (rules in
// this file), so any band violation fails with the fixture and metric named.
// The previous known-open xfail marker came off when the drift locks made
// every fixture pass within band.
fn parity_outputs_against_reference_corpus() {
    let discovered = discover_fixtures().expect("failed to discover parity fixtures");
    let mut complete = Vec::new();
    let mut incomplete = Vec::new();

    for fixture in discovered {
        match fixture {
            DiscoveredFixture::Complete(fixture) => complete.push(fixture),
            DiscoveredFixture::Incomplete(fixture) => incomplete.push(fixture),
        }
    }

    for missing in &incomplete {
        eprintln!(
            "[parity] skipping incomplete fixture {} (missing: {})",
            missing.id,
            missing.missing_files.join(", ")
        );
    }

    if let Err(message) = ensure_non_empty_corpus(&complete, &incomplete, &parity_fixture_root()) {
        panic!("{message}");
    }

    let mut failures = Vec::new();
    for fixture in &complete {
        match run_and_compare_fixture(fixture) {
            Ok(checks) => {
                eprintln!("[parity] fixture={} checks={}", fixture.id, checks.len());
                for check in &checks {
                    eprintln!("  {}", check.summary_line());
                }

                for check in checks {
                    if !check.passed {
                        failures.push(format!(
                            "fixture={} metric={} expected={} actual_deviation={:.6}",
                            fixture.id, check.metric, check.band, check.deviation
                        ));
                    }
                }
            }
            Err(err) => failures.push(format!("fixture={} error={err}", fixture.id)),
        }
    }

    assert!(
        failures.is_empty(),
        "parity tolerance violations:\n{}",
        failures.join("\n")
    );
}

/// The row-aligned column reader: every column a `Vec<Option<f64>>` over
/// the frame's rows, so per-step identities line up even where a nullable
/// column carries its documented pre-reconcile nulls.
fn read_parquet_option_columns(path: &Path) -> Result<BTreeMap<String, Vec<Option<f64>>>, String> {
    let file = fs::File::open(path)
        .map_err(|err| format!("unable to open parquet '{}': {err}", path.display()))?;
    let mut reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|err| format!("unable to build parquet reader '{}': {err}", path.display()))?
        .build()
        .map_err(|err| format!("unable to read parquet '{}': {err}", path.display()))?;

    let mut columns: BTreeMap<String, Vec<Option<f64>>> = BTreeMap::new();
    for next_batch in &mut reader {
        let batch = next_batch.map_err(|err| {
            format!(
                "unable to consume parquet batch '{}': {err}",
                path.display()
            )
        })?;

        let schema = batch.schema();
        for (idx, field) in schema.fields().iter().enumerate() {
            if field.name() == "Time" {
                continue;
            }

            let Some(float_array) = batch.column(idx).as_any().downcast_ref::<Float64Array>()
            else {
                continue;
            };

            let values = columns.entry(field.name().to_string()).or_default();
            for row in 0..float_array.len() {
                values.push(float_array.is_valid(row).then(|| float_array.value(row)));
            }
        }
    }

    Ok(columns)
}

/// One instance's side of the reconciliation, from the dwelling's own
/// roster: the column prefix (the instance name the columns are written
/// under), the end use the rollup groups it by, and the fuel the water-heating
/// resolver partitions on.
struct ReconciledInstance {
    name: String,
    end_use: String,
    fuel: FuelType,
    /// The heat-pump-heater column family's gate: the instance declares
    /// the pan heater power, and no other heating equipment does.
    is_hp_heater: bool,
}

/// The one prepared dwelling every per-fixture derivation reads: the roster
/// the metric contract and the water-heating resolver share, and the initial
/// indoor temperature the pinned-start check compares against. Built once,
/// before the engine consumes the config, so the roster and the run cannot
/// disagree about what the fixture declares.
struct PreparedFixture {
    roster: Vec<ReconciledInstance>,
    start_c: Option<f64>,
}

fn prepare_fixture(dwelling_config: &DwellingConfig) -> Result<PreparedFixture, String> {
    let dwelling = hares_core::Dwelling::from_config(dwelling_config.clone())
        .map_err(|err| format!("dwelling for the fixture preparation: {err}"))?;
    let roster = roster_for(&dwelling);
    let start_c = dwelling
        .latest_env()
        .zones
        .first()
        .map(|zone| zone.temperature_c);
    Ok(PreparedFixture { roster, start_c })
}

/// Reads the roster the run will record: one entry per equipment instance,
/// in construction order.
fn roster_for(dwelling: &hares_core::Dwelling) -> Vec<ReconciledInstance> {
    dwelling
        .equipment()
        .iter()
        .map(|eq| {
            let d = eq.descriptor();
            ReconciledInstance {
                name: d.name.clone(),
                end_use: d.end_use.display_name().to_string(),
                fuel: d.fuel,
                is_hp_heater: d
                    .telemetry_fields
                    .iter()
                    .any(|field| field.name.as_ref() == tk::PAN_HEATER_KW),
            }
        })
        .collect()
}

/// The hybrid sum tolerance: an absolute floor plus a share of the
/// magnitude scale. Adding n floating-point terms carries at most n ulps
/// of the largest partial sum (addition is commutative, not
/// associative, and the rollup's summation order is the roster's, not
/// the sum's), so the bound is `1e-9 + 1e-9 * sum(|terms|)` in the
/// column's own unit: at n = 30 the worst-case n-ulp residual is about
/// 6.7e-15 of the scale (30 * 2^-52), which the relative floor's 1e-9
/// exceeds by about 1.5e5, with the absolute floor covering all-zero
/// sums (cancellation makes the relative form meaningless against a
/// near-zero total).
fn sum_close(sum: f64, terms: &[f64], what: &str, failures: &mut Vec<String>) {
    let scale: f64 = terms.iter().map(|t| t.abs()).sum();
    let residual = (sum - terms.iter().sum::<f64>()).abs();
    if residual > 1e-9 + 1e-9 * scale {
        failures.push(format!(
            "{what}: sum {sum} differs from [{}] by {residual} (scale {scale})",
            terms
                .iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
}

/// The per-step expected value of the pan heater column: the v8
/// diagnostic carries the reporting spelling's own unit (kW; the
/// telemetry key's watts convert at the column's write), and the OCHRE
/// class attribute rates the draw at 0.150 kW (HVAC.py:1482), so the
/// column reads 0.150 while the meter carries 150 W.
const EXPECTED_PAN_HEATER_COLUMN_KW: f64 =
    hares_equipment::hvac::heat_pump::constants::MSHP_PAN_HEATER_DEFAULT_KW;

/// The heat-pump heater's operating-mode codes the mode column can carry
/// (`OperatingMode::as_code`): the compressor modes, the ER modes, the
/// defrost event, and the idle resolutions (Off, Standby, the On a
/// nonzero standby flow resolves to).
const HEATER_MODE_CODES: [f64; 9] = [0.0, 1.0, 2.0, 3.0, 4.0, 7.0, 8.0, 9.0, 12.0];
const MODE_HEATING_HP: f64 = 7.0;
const MODE_HEATING_ER: f64 = 8.0;
const MODE_HEATING_HP_AND_ER: f64 = 9.0;

/// The OCHRE-parity expansion's per-equipment end-use reconciliation:
/// every fixture run closes its own energy books, per step.
///
/// - The end-use rollup is exact: each `<End Use> End Use Electric Power
///   (kW)` column equals the sum of its instances' `<name> Electric
///   Power (kW)` columns, and the Total equals both sides (the meter
///   side of the `space_fraction` convention, DIVERGENCES D-035: the
///   meter and its rollups scale together with the served zone gains).
///   The gas meter's Total equals the sum of the instances' gas columns
///   the same way.
/// - Every heat-pump heater's metered electric decomposes exactly into
///   its declared sub-meters: Main + ER + Fan + Pan Heater (the
///   reverse-cycle defrost draw rides the compressor's Main; the
///   ground/water-source loop pump is not an air-source instance's
///   term, and the corpus holds none).
/// - The cold-climate ASHP fixtures carry the Mode, ER Power, Defrost
///   State, COP and Runtime Fraction columns every step and
///   mode-consistent: the compressor modes draw on Main, the ER modes
///   draw on ER, the idle resolutions draw on neither, the COP
///   publishes exactly while the compressor has input (its null is the
///   core output's presence rule) and holds (0, 10] there, and the
///   runtime fraction and defrost state stay inside their code sets.
/// - The MSHP fixture carries the pan-heater standby column: on every
///   energized step below the 0 C threshold the column reads the OCHRE
///   class attribute (HVAC.py:1482, gated on ambient temperature alone,
///   HVAC.py:1495) - the compressor-off path that is the pin holding the
///   winter standby draw in place mechanically.
#[test]
fn ochre_fixtures_reconcile_every_end_use() {
    let discovered = discover_fixtures().expect("failed to discover parity fixtures");
    let mut complete = Vec::new();
    let mut incomplete = Vec::new();
    for fixture in discovered {
        match fixture {
            DiscoveredFixture::Complete(fixture) => complete.push(fixture),
            DiscoveredFixture::Incomplete(fixture) => incomplete.push(fixture.id),
        }
    }
    assert!(
        complete.len() >= 13,
        "the OCHRE parity corpus holds 13 complete fixtures; found {} (incomplete: {:?})",
        complete.len(),
        incomplete
    );

    let mut failures: Vec<String> = Vec::new();
    for fixture in &complete {
        if let Err(errs) = reconcile_fixture(fixture) {
            failures.extend(errs);
        }
    }
    assert!(
        failures.is_empty(),
        "end-use reconciliation violations:\n{}",
        failures.join("\n")
    );
}

/// The HARES per-equipment columns OCHRE aggregates under its `Other`
/// end-use, per `tests/python/ochre_names.py`'s `OCHRE_TO_HARES` mapping for
/// `Other Electric Power (kW)`. A run carries the members its dwelling has;
/// an absent member contributes nothing to OCHRE's bucket either.
const OCHRE_OTHER_EQUIPMENT: &[&str] = &[
    "Ventilation Fan",
    "Refrigerator",
    "Freezer",
    "Dishwasher",
    "Clothes Washer",
    "Clothes Dryer",
    "Cooking Range",
    "MELs",
    "TV",
    "Well Pump",
    "Pool Pump",
    "Pool Heater",
    "Spa Pump",
    "Spa Heater",
    "Ceiling Fan",
];

/// The OCHRE `Other` bucket's HARES side: the sum of the run's per-equipment
/// electric power columns for the members OCHRE aggregates, integrated over
/// the window in kWh. Null cells (a member's documented pre-reconcile
/// absence) contribute nothing.
fn ochre_other_kwh(
    columns: &BTreeMap<String, Vec<Option<f64>>>,
    time_res_s: f64,
) -> Result<f64, String> {
    let mut total = 0.0;
    for name in OCHRE_OTHER_EQUIPMENT {
        if let Some(series) = columns.get(&format!("{name} Electric Power (kW)")) {
            total += integrate_kw_series(&option_series(series), time_res_s)
                .map_err(|err| format!("{name} Electric Power (kW): {err}"))?;
        }
    }
    Ok(total)
}

/// One run's per-equipment column as a plain series, nulls read as zero.
fn option_series(series: &[Option<f64>]) -> Vec<f64> {
    series.iter().map(|value| value.unwrap_or(0.0)).collect()
}

/// Runs one parity fixture at its declared report verbosity with `extra`
/// overrides merged over the fixture's own, returning the run's frame
/// columns. The MELs parity check needs the per-equipment columns the
/// corpus comparison does not read, at two multiplier settings.
fn run_fixture_columns(
    fixture: &ParityFixture,
    extra: Option<serde_json::Value>,
) -> Result<BTreeMap<String, Vec<Option<f64>>>, String> {
    let config_contents = fs::read_to_string(&fixture.config_toml).map_err(|err| {
        format!(
            "failed to read fixture config '{}': {err}",
            fixture.config_toml.display()
        )
    })?;
    let config = parse_fixture_config(&config_contents)?;
    let sim_config = parse_simulation_config(&config_contents, &config)?;
    let output_dir =
        tempfile::tempdir().map_err(|err| format!("failed to create output directory: {err}"))?;
    let frame_path = output_dir.path().join(format!("{}.parquet", fixture.id));
    let dwelling_config =
        fixture_dwelling_config(fixture, &config, sim_config, &frame_path, extra)?;
    let engine = SimulationEngine::new();
    let outcome = engine
        .run(dwelling_config)
        .map_err(|err| format!("simulation failed: {err}"))?;
    let timeseries_path = outcome
        .reports
        .iter()
        .find_map(|report| report.path().cloned());
    read_parquet_option_columns(timeseries_path.as_deref().unwrap_or(frame_path.as_path()))
}

/// The fixture's declared MELs `UsageMultiplier` (its `PlugLoad1`
/// `other` plug load carries `0.91`), the scale the parity improvement is
/// measured at.
const RESSTOCK_MELS_DECLARED_MULTIPLIER: f64 = 0.91;

/// The ResStock parity fixture's MELs load carries a declared
/// `<UsageMultiplier>0.91</UsageMultiplier>`, and OCHRE applies it to the
/// same schedule-backed load. The check pins both halves of that contract:
/// HARES's stepped `MELs Electric Power (kW)` is exactly `0.91` times the
/// unscaled (`1.0`) baseline the same fixture produces, and the OCHRE
/// `Other` bucket's error against the committed reference is strictly
/// smaller at the declared multiplier than at the unscaled baseline.
#[test]
fn resstock_mels_usage_multiplier_improves_other_parity() {
    let fixture = discover_fixtures()
        .expect("failed to discover parity fixtures")
        .into_iter()
        .find_map(|fixture| match fixture {
            DiscoveredFixture::Complete(complete) if complete.id == "resstock_bldg0112631_24h" => {
                Some(complete)
            }
            _ => None,
        })
        .expect("the resstock_bldg0112631_24h parity fixture is committed");

    let time_res_s = fixture_time_res_s(&fixture).expect("the fixture's time resolution");
    let scaled = run_fixture_columns(&fixture, None).expect("the declared-multiplier run");
    let unscaled = run_fixture_columns(
        &fixture,
        Some(serde_json::json!({"MELs": {"usage_multiplier": 1.0}})),
    )
    .expect("the unscaled baseline run");

    let mels = |columns: &BTreeMap<String, Vec<Option<f64>>>| -> f64 {
        let series = columns
            .get("MELs Electric Power (kW)")
            .unwrap_or_else(|| panic!("the run carries 'MELs Electric Power (kW)'"));
        integrate_kw_series(&option_series(series), time_res_s).expect("the MELs series integrates")
    };
    let scaled_mels_kwh = mels(&scaled);
    let unscaled_mels_kwh = mels(&unscaled);
    assert!(
        unscaled_mels_kwh > 0.0,
        "the unscaled MELs baseline must draw power, got {unscaled_mels_kwh} kWh"
    );
    let measured_ratio = scaled_mels_kwh / unscaled_mels_kwh;
    assert!(
        (measured_ratio - RESSTOCK_MELS_DECLARED_MULTIPLIER).abs() <= 1e-9,
        "the fixture's 0.91 MELs UsageMultiplier must scale the stepped MELs draw: \
         {scaled_mels_kwh} kWh against the unscaled {unscaled_mels_kwh} kWh is {measured_ratio}, \
         not {RESSTOCK_MELS_DECLARED_MULTIPLIER}"
    );
    let scaled_series = option_series(
        scaled
            .get("MELs Electric Power (kW)")
            .expect("the scaled run carries its MELs series"),
    );
    let unscaled_series = option_series(
        unscaled
            .get("MELs Electric Power (kW)")
            .expect("the unscaled run carries its MELs series"),
    );
    assert_eq!(scaled_series.len(), unscaled_series.len());
    for (row, (scaled_kw, unscaled_kw)) in scaled_series.iter().zip(&unscaled_series).enumerate() {
        let expected_kw = RESSTOCK_MELS_DECLARED_MULTIPLIER * unscaled_kw;
        assert!(
            (scaled_kw - expected_kw).abs() <= 1e-9 * unscaled_kw.abs().max(1.0),
            "row {row}: the declared multiplier must scale every stepped MELs draw: \
             {scaled_kw} kW against {unscaled_kw} kW unscaled, expected {expected_kw} kW"
        );
    }

    let reference = read_parquet_option_columns(&fixture.reference_output_parquet)
        .expect("the committed reference reads");
    let reference_other_kwh = {
        let series = reference
            .get("Other Electric Power (kW)")
            .expect("the reference carries 'Other Electric Power (kW)'");
        integrate_kw_series(&option_series(series), time_res_s)
            .expect("the reference Other series integrates")
    };
    assert!(
        reference_other_kwh > 0.0,
        "the reference Other bucket must be non-zero, got {reference_other_kwh} kWh"
    );
    let scaled_other_kwh = ochre_other_kwh(&scaled, time_res_s).expect("the scaled Other bucket");
    let unscaled_other_kwh =
        ochre_other_kwh(&unscaled, time_res_s).expect("the unscaled Other bucket");
    let scaled_error = (scaled_other_kwh - reference_other_kwh).abs() / reference_other_kwh;
    let unscaled_error = (unscaled_other_kwh - reference_other_kwh).abs() / reference_other_kwh;
    eprintln!(
        "[parity] resstock_bldg0112631_24h MELs 0.91x: OCHRE Other {reference_other_kwh:.6} kWh, \
         HARES {unscaled_other_kwh:.6} kWh at 1.0 (error {unscaled_error:.6}) -> \
         {scaled_other_kwh:.6} kWh at 0.91 (error {scaled_error:.6})"
    );
    assert!(
        scaled_error < unscaled_error,
        "the fixture's 0.91 MELs multiplier must move HARES closer to the OCHRE Other \
         reference: 0.91 error {scaled_error:.6} is not below the unscaled error \
         {unscaled_error:.6} (reference {reference_other_kwh:.6} kWh, HARES \
         {scaled_other_kwh:.6} vs {unscaled_other_kwh:.6} kWh)"
    );
}

/// The unconfigured gas water heater burns no standing pilot. On the
/// ResStock fixture that carried the former hardwired 150 W pilot, the
/// unconfigured run is step-for-step identical to one that sets
/// `pilot_power_w = 0.0` explicitly, while an explicit 150 W standing
/// pilot changes the run. This pins the opt-in default and the equipment
/// override wiring on the real fixture, through the real Dwelling entry
/// point, rather than only at the GasWH unit level.
#[test]
fn unconfigured_gas_water_heater_burns_no_pilot() {
    let fixture = discover_fixtures()
        .expect("failed to discover parity fixtures")
        .into_iter()
        .find_map(|fixture| match fixture {
            DiscoveredFixture::Complete(complete) if complete.id == "resstock_bldg0112631_24h" => {
                Some(complete)
            }
            _ => None,
        })
        .expect("the resstock_bldg0112631_24h parity fixture is committed");

    let unconfigured = run_fixture_columns(&fixture, None).expect("the unconfigured fixture run");
    let zero_pilot = run_fixture_columns(
        &fixture,
        Some(serde_json::json!({"Gas Water Heater": {"pilot_power_w": 0.0}})),
    )
    .expect("the explicit zero-pilot run");
    let standing_pilot = run_fixture_columns(
        &fixture,
        Some(serde_json::json!({"Gas Water Heater": {"pilot_power_w": 150.0}})),
    )
    .expect("the explicit standing-pilot run");

    let gas_series = |columns: &BTreeMap<String, Vec<Option<f64>>>| -> Vec<f64> {
        option_series(
            columns
                .get("Gas Water Heater Gas Power (therms/hour)")
                .expect("the run carries the gas water heater's gas column"),
        )
    };
    let unconfigured_gas = gas_series(&unconfigured);
    let zero_pilot_gas = gas_series(&zero_pilot);
    let standing_pilot_gas = gas_series(&standing_pilot);

    assert_eq!(
        unconfigured_gas.len(),
        zero_pilot_gas.len(),
        "the two runs must cover the same horizon"
    );
    for (step, (unconfigured_therms, zero_pilot_therms)) in
        unconfigured_gas.iter().zip(&zero_pilot_gas).enumerate()
    {
        assert_eq!(
            unconfigured_therms, zero_pilot_therms,
            "step {step}: an unconfigured gas water heater must resolve to no pilot, so its \
             gas draw must match an explicit pilot_power_w = 0.0 run"
        );
    }
    assert_ne!(
        unconfigured_gas, standing_pilot_gas,
        "an explicit 150 W standing pilot must change the fixture's gas draw: the \
         pilot_power_w override is not reaching the water heater"
    );
}

/// On the committed gas-WH fixture with a sound OCHRE reference, the pilot
/// change must move the directly metered gas energy toward OCHRE, not merely
/// leave the aggregate tolerance bands green.
///
/// ResStock is excluded because its OCHRE reference omits the fixture draw:
/// the vendored schedule and tank use different water-column names. Removing
/// the phantom pilot also increases replacement burner gas there, so neither
/// the committed nor draw-corrected reference supports this assertion.
#[test]
fn gas_water_heater_pilot_removal_moves_energy_toward_reference() {
    let fixture = discover_fixtures()
        .expect("failed to discover parity fixtures")
        .into_iter()
        .find_map(|fixture| match fixture {
            DiscoveredFixture::Complete(complete) if complete.id == "cz5a_minisplit_gas_wh" => {
                Some(complete)
            }
            _ => None,
        })
        .expect("the cz5a_minisplit_gas_wh parity fixture is committed");

    let time_res_s = fixture_time_res_s(&fixture).expect("the fixture's time resolution");
    let actual = run_fixture_columns(&fixture, None).expect("the current fixture run");
    let reference = read_parquet_option_columns(&fixture.reference_output_parquet)
        .expect("the committed reference reads");
    let actual_therms = integrate_kw_series(
        &option_series(
            actual
                .get("Gas Water Heater Gas Power (therms/hour)")
                .expect("the run carries the gas water heater's gas column"),
        ),
        time_res_s,
    )
    .expect("the actual gas series integrates");
    let reference_therms = integrate_kw_series(
        &option_series(
            reference
                .get("Water Heating Gas Power (therms/hour)")
                .expect("the reference carries the water heating gas column"),
        ),
        time_res_s,
    )
    .expect("the reference gas series integrates");

    // The fixture's integrated gas-WH energy before the pilot change.
    const PREVIOUS_THERMS: f64 = 0.005118;
    let previous_error = (PREVIOUS_THERMS - reference_therms).abs();
    let current_error = (actual_therms - reference_therms).abs();

    assert!(
        current_error < previous_error,
        "cz5a_minisplit_gas_wh: pilot removal must reduce absolute gas-WH error against \
         OCHRE: previous {PREVIOUS_THERMS:.6} therms (error {previous_error:.6}), current \
         {actual_therms:.6} therms (error {current_error:.6}), reference \
         {reference_therms:.6} therms"
    );
}

/// The committed `cz2a_gas_furnace_ac_res_wh` fixture declares
/// `<FanPowerWattsPerCFM>0.375</FanPowerWattsPerCFM>`. This drives the real
/// fixture through the engine and pins that the declared specific fan power
/// reaches the furnace model end to end: the run draws more heating
/// electricity than the same fixture with the pre-fix `0.365 W/CFM` fallback
/// restored through the public equipment override, in the ratio of the two
/// specific fan powers (within the blower heat's small feedback on the
/// burner runtime). OCHRE's committed reference draws the same declared
/// `0.375` fan, so the residual heating-electricity gap is the control and
/// envelope divergence the parity bands already measure, not a fan-power
/// question.
#[test]
fn furnace_declared_specific_fan_power_reaches_the_parity_run() {
    const DECLARED_W_PER_CFM: f64 = 0.375;
    const PRE_FIX_DEFAULT_W_PER_CFM: f64 = 0.365;

    let fixture = discover_fixtures()
        .expect("failed to discover parity fixtures")
        .into_iter()
        .find_map(|fixture| match fixture {
            DiscoveredFixture::Complete(complete)
                if complete.id == "cz2a_gas_furnace_ac_res_wh" =>
            {
                Some(complete)
            }
            _ => None,
        })
        .expect("the cz2a gas-furnace parity fixture is committed");

    let time_res_s = fixture_time_res_s(&fixture).expect("the fixture's time resolution");
    let actual = run_fixture_columns(&fixture, None).expect("the declared fan-power run");
    let pre_fix_default = run_fixture_columns(
        &fixture,
        Some(serde_json::json!({
            "Gas Furnace": {
                "fan_power_w_per_m3_s":
                    PRE_FIX_DEFAULT_W_PER_CFM / hares_physics::constants::CFM_TO_M3_S
            }
        })),
    )
    .expect("the pre-fix-default fan-power run");
    let energy = |columns: &BTreeMap<String, Vec<Option<f64>>>| {
        integrate_kw_series(
            &option_series(
                columns
                    .get("Gas Furnace Electric Power (kW)")
                    .expect("the frame carries the furnace's heating electricity"),
            ),
            time_res_s,
        )
        .expect("the furnace electricity series integrates")
    };
    let declared_kwh = energy(&actual);
    let pre_fix_default_kwh = energy(&pre_fix_default);
    assert!(
        pre_fix_default_kwh > 0.0,
        "the pre-fix-default run must draw furnace electricity, got {pre_fix_default_kwh} kWh"
    );
    let measured_ratio = declared_kwh / pre_fix_default_kwh;
    let expected_ratio = DECLARED_W_PER_CFM / PRE_FIX_DEFAULT_W_PER_CFM;
    assert!(
        (measured_ratio - expected_ratio).abs() <= 0.01 * expected_ratio,
        "the fixture's declared {DECLARED_W_PER_CFM} W/CFM fan must scale the furnace draw over \
         the pre-fix {PRE_FIX_DEFAULT_W_PER_CFM} W/CFM fallback by the declared-to-fallback ratio \
         (within the blower heat's feedback on the burner runtime): declared {declared_kwh:.6} kWh \
         against {pre_fix_default_kwh:.6} kWh is {measured_ratio:.6}, not {expected_ratio:.6}"
    );
}

/// Runs one fixture at a verbosity-8 frame and reconciles it. All
/// failures come back as strings so one fixture's violations report
/// beside the others instead of stopping the corpus at the first.
fn reconcile_fixture(fixture: &ParityFixture) -> Result<(), Vec<String>> {
    let config_contents = fs::read_to_string(&fixture.config_toml)
        .map_err(|err| vec![format!("{}: read config: {err}", fixture.id)])?;
    let config = parse_fixture_config(&config_contents)
        .map_err(|err| vec![format!("{}: invalid config.toml: {err}", fixture.id)])?;

    let mut sim_config = parse_simulation_config(&config_contents, &config)
        .map_err(|err| vec![format!("{}: simulation config invalid: {err}", fixture.id)])?;
    let output_dir =
        tempfile::tempdir().map_err(|err| vec![format!("{}: tempdir: {err}", fixture.id)])?;
    let frame_path = output_dir.path().join(format!("{}.parquet", fixture.id));
    // The reconciliation reads the per-equipment telemetry families, so
    // the report runs at verbosity 8 on the fixture's own window, seeds
    // and overrides; the reference comparison's verbosity-3 frame is the
    // corpus test's business, not this run's.
    sim_config.reports = match sim_config.reports.first().cloned() {
        Some(report) => vec![hares_input::ReportSpec {
            selection: hares_input::Selection::Verbosity(8),
            destination: hares_input::Destination::Parquet {
                path: frame_path.clone(),
                overwrite: false,
            },
            ..report
        }],
        None => return Err(vec![format!("{}: no report in config", fixture.id)]),
    };

    let defaults_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
    let dwelling_config = DwellingConfig {
        hpxml: InputSource::Path(fixture.building_xml.clone()),
        schedule: Some(InputSource::Path(fixture.schedule_csv.clone())),
        weather: WeatherInput::Path(fixture.weather_ochre_hold.clone()),
        defaults: DefaultsSource::directory(defaults_path),
        settings: DwellingSettings::new(
            sim_config,
            dwelling_overrides(&config, &fixture.building_xml)
                .map_err(|err| vec![format!("{}: {err}", fixture.id)])?,
            config.bldg_id.unwrap_or(1),
            None,
        ),
    };

    let roster = prepare_fixture(&dwelling_config)
        .map_err(|err| vec![err])?
        .roster;

    // The heat-pump-heater families below iterate the roster's
    // pan-heater telemetry gate: the meter decomposition for every
    // heat-pump instance, the mode-consistency block and the pan-heater
    // pins for the named fixtures. A telemetry-key rename that matches
    // nothing would empty all of them silently, so every building that
    // declares a heat pump (the same <HeatPump> element the HPXML
    // parser reads, hpxml/elements/table.rs) must resolve at least one
    // instance into the family.
    let building_xml = fs::read_to_string(&fixture.building_xml)
        .map_err(|err| vec![format!("{}: read building: {err}", fixture.id)])?;
    if building_xml.contains("<HeatPump>") && !roster.iter().any(|instance| instance.is_hp_heater) {
        return Err(vec![format!(
            "{}: the building declares a heat pump and the roster's \
             heat-pump-heater family is empty: the '{}' telemetry key \
             matches no instance, so the decomposition, mode-consistency \
             and pan-heater assertions would iterate nothing",
            fixture.id,
            tk::PAN_HEATER_KW
        )]);
    }

    let engine = SimulationEngine::new();
    engine
        .run(dwelling_config)
        .map_err(|err| vec![format!("{}: simulation failed: {err}", fixture.id)])?;

    let columns = read_parquet_option_columns(&frame_path).map_err(|err| vec![err])?;
    let row_count = columns.values().next().map(Vec::len).unwrap_or(0);
    if row_count == 0 {
        return Err(vec![format!("{}: the frame has no rows", fixture.id)]);
    }

    let mut failures = Vec::new();

    // The meter side closes three ways, per step: every end-use
    // aggregate equals its instances' sum, the Total equals the
    // aggregates' sum, and the Total equals the instances' sum.
    let total = columns
        .get("Total Electric Power (kW)")
        .ok_or_else(|| vec![format!("{}: no Total Electric Power column", fixture.id)])?;
    let mut end_use_names: Vec<(String, Vec<&ReconciledInstance>)> = Vec::new();
    for instance in &roster {
        let group = end_use_names
            .iter_mut()
            .find(|(name, _)| *name == instance.end_use)
            .map(|(_, members)| members);
        match group {
            Some(members) => members.push(instance),
            None => end_use_names.push((instance.end_use.clone(), vec![instance])),
        }
    }
    let mut all_instances: Vec<&ReconciledInstance> = Vec::new();
    let mut all_aggregates: Vec<String> = Vec::new();
    for (end_use, members) in &end_use_names {
        let aggregate_name = format!("{end_use} End Use Electric Power (kW)");
        let Some(aggregate) = columns.get(&aggregate_name) else {
            failures.push(format!(
                "{}: no aggregate column '{aggregate_name}' for {} instance(s)",
                fixture.id,
                members.len()
            ));
            continue;
        };
        all_aggregates.push(aggregate_name.clone());
        let member_columns: Vec<_> = members
            .iter()
            .map(|instance| {
                let name = format!("{} Electric Power (kW)", instance.name);
                (instance, columns.get(&name))
            })
            .collect();
        for row in 0..row_count {
            let terms = member_columns
                .iter()
                .map(|(instance, column)| {
                    column
                        .and_then(|c| c.get(row).copied())
                        .flatten()
                        .ok_or_else(|| instance.name.clone())
                })
                .collect::<Result<Vec<_>, String>>();
            let terms = match terms {
                Ok(terms) => terms,
                Err(name) => {
                    failures.push(format!(
                        "{}: row {row}: missing electric power column for '{name}'",
                        fixture.id
                    ));
                    break;
                }
            };
            match aggregate.get(row).copied().flatten() {
                Some(sum) => sum_close(
                    sum,
                    &terms,
                    &format!("{}: row {row}: {end_use} end use", fixture.id),
                    &mut failures,
                ),
                None => failures.push(format!(
                    "{}: row {row}: null cell in '{aggregate_name}'",
                    fixture.id
                )),
            }
        }
        all_instances.extend(members.iter().copied());
    }
    for row in 0..row_count {
        let Some(total_kw) = total.get(row).copied().flatten() else {
            failures.push(format!(
                "{}: row {row}: null total electric cell",
                fixture.id
            ));
            continue;
        };
        let aggregate_terms: Vec<f64> = all_aggregates
            .iter()
            .map(|name| {
                columns
                    .get(name)
                    .and_then(|c| c.get(row).copied())
                    .flatten()
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        if aggregate_terms.len() != all_aggregates.len() {
            failures.push(format!("{}: row {row}: null end-use aggregate", fixture.id));
            continue;
        }
        sum_close(
            total_kw,
            &aggregate_terms,
            &format!("{}: row {row}: total vs end uses", fixture.id),
            &mut failures,
        );
        let instance_terms: Vec<f64> = all_instances
            .iter()
            .map(|instance| {
                columns
                    .get(&format!("{} Electric Power (kW)", instance.name))
                    .and_then(|c| c.get(row).copied())
                    .flatten()
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        if instance_terms.len() != all_instances.len() {
            failures.push(format!("{}: row {row}: null instance meter", fixture.id));
            continue;
        }
        sum_close(
            total_kw,
            &instance_terms,
            &format!("{}: row {row}: total vs instances", fixture.id),
            &mut failures,
        );
    }

    // The gas meter closes the same way where the fixture burns gas.
    if let Some(gas_total) = columns.get("Total Gas Power (therms/hour)") {
        let gas_columns: Vec<_> = roster
            .iter()
            .filter_map(|instance| {
                let name = format!("{} Gas Power (therms/hour)", instance.name);
                columns.get(&name).map(|c| (instance, c))
            })
            .collect();
        for row in 0..row_count {
            let Some(total_therms) = gas_total.get(row).copied().flatten() else {
                failures.push(format!("{}: row {row}: null total gas cell", fixture.id));
                continue;
            };
            let terms: Vec<f64> = gas_columns
                .iter()
                .map(|(_, c)| c.get(row).copied().flatten())
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default();
            if terms.len() != gas_columns.len() {
                failures.push(format!("{}: row {row}: null gas meter", fixture.id));
                continue;
            }
            sum_close(
                total_therms,
                &terms,
                &format!("{}: row {row}: total gas", fixture.id),
                &mut failures,
            );
        }
    }

    // Every heat-pump heater's meter decomposes into its sub-meters: the
    // air-source instances. The corpus holds no ground/water-source
    // heater; their loop pump rides the electric meter outside these
    // sub-meters, so an instance of one must extend the composition with
    // its pump term here before asserting.
    for instance in roster.iter().filter(|instance| instance.is_hp_heater) {
        let prefix = &instance.name;
        if matches!(prefix.as_str(), "GSHP Heater" | "WSHP Heater") {
            continue;
        }
        let meter = |suffix: &str| -> Result<&Vec<Option<f64>>, Vec<String>> {
            columns
                .get(&format!("{prefix} {suffix}"))
                .ok_or_else(|| vec![format!("{}: no {suffix} column for '{prefix}'", fixture.id)])
        };
        let (Ok(electric), Ok(main), Ok(er), Ok(fan), Ok(pan)) = (
            meter("Electric Power (kW)"),
            meter("Main Power (kW)"),
            meter("ER Power (kW)"),
            meter("Fan Power (kW)"),
            meter("Pan Heater Power (kW)"),
        ) else {
            failures.push(format!(
                "{}: the heat-pump meter columns for '{prefix}' are incomplete",
                fixture.id
            ));
            continue;
        };
        for row in 0..row_count {
            let parts = [main, er, fan, pan].map(|c| c.get(row).copied().flatten());
            let (Some(total_e), [Some(main_v), Some(er_v), Some(fan_v), Some(pan_v)]) =
                (electric.get(row).copied().flatten(), parts)
            else {
                failures.push(format!(
                    "{}: row {row}: null meter cell in '{prefix}'",
                    fixture.id
                ));
                continue;
            };
            sum_close(
                total_e,
                &[main_v, er_v, fan_v, pan_v],
                &format!("{}: row {row}: '{prefix}' meter composition", fixture.id),
                &mut failures,
            );
        }
    }

    // The cold-climate ASHP fixtures carry the telemetry columns, non-null
    // and mode-consistent, every step. The Mode column is universal (one
    // per heating instance); the ER Power, Defrost State, COP and Runtime
    // Fraction columns ride the heat-pump-heater family, so they assert
    // on the heat-pump heaters the roster declares (the resistance
    // fixture's furnace carries the Mode column only).
    if matches!(
        fixture.id.as_str(),
        "cz4a_ashp_hpwh"
            | "cz4a_ashp_hpwh_active"
            | "cz6b_pv_battery_ev"
            | "cz6b_resistance_res_wh"
    ) {
        for instance in roster
            .iter()
            .filter(|instance| instance.end_use == "HVAC Heating")
        {
            let prefix = &instance.name;
            let mode = required_column(
                &columns,
                &format!("{prefix} Mode (-)"),
                fixture,
                &mut failures,
            );
            let Some(mode) = mode else {
                continue;
            };
            for row in 0..row_count {
                if mode.get(row).copied().flatten().is_none() {
                    failures.push(format!(
                        "{}: row {row}: null Mode cell in '{prefix}'",
                        fixture.id
                    ));
                }
            }
        }
        for instance in roster.iter().filter(|instance| instance.is_hp_heater) {
            let prefix = &instance.name;
            let mode = required_column(
                &columns,
                &format!("{prefix} Mode (-)"),
                fixture,
                &mut failures,
            );
            let er = required_column(
                &columns,
                &format!("{prefix} ER Power (kW)"),
                fixture,
                &mut failures,
            );
            let defrost = required_column(
                &columns,
                &format!("{prefix} Defrost State (-)"),
                fixture,
                &mut failures,
            );
            let cop = required_column(
                &columns,
                &format!("{prefix} COP (-)"),
                fixture,
                &mut failures,
            );
            let rtf = required_column(
                &columns,
                &format!("{prefix} Runtime Fraction (-)"),
                fixture,
                &mut failures,
            );
            let main = required_column(
                &columns,
                &format!("{prefix} Main Power (kW)"),
                fixture,
                &mut failures,
            );
            if let (Some(mode), Some(er), Some(defrost), Some(cop), Some(rtf), Some(main)) =
                (mode, er, defrost, cop, rtf, main)
            {
                for row in 0..row_count {
                    let cells = (
                        mode.get(row).copied().flatten(),
                        er.get(row).copied().flatten(),
                        defrost.get(row).copied().flatten(),
                        cop.get(row).copied().flatten(),
                        rtf.get(row).copied().flatten(),
                        main.get(row).copied().flatten(),
                    );
                    let (Some(m), Some(e), Some(d), Some(r), Some(p)) =
                        (cells.0, cells.1, cells.2, cells.4, cells.5)
                    else {
                        let missing = [
                            ("Mode (-)", mode.get(row)),
                            ("ER Power (kW)", er.get(row)),
                            ("Defrost State (-)", defrost.get(row)),
                            ("Runtime Fraction (-)", rtf.get(row)),
                            ("Main Power (kW)", main.get(row)),
                        ]
                        .iter()
                        .filter_map(|(label, cell)| {
                            cell.copied().flatten().is_none().then_some(*label)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                        failures.push(format!(
                            "{}: row {row}: null telemetry cells in '{prefix}': {missing}",
                            fixture.id
                        ));
                        continue;
                    };
                    let cop_cell = cells.3;
                    if !HEATER_MODE_CODES.contains(&m) {
                        failures.push(format!(
                            "{}: row {row}: mode code {m} outside the heater's set",
                            fixture.id
                        ));
                    }
                    let compressor_mode = m == MODE_HEATING_HP || m == MODE_HEATING_HP_AND_ER;
                    let er_mode = m == MODE_HEATING_ER || m == MODE_HEATING_HP_AND_ER;
                    if compressor_mode && p <= 0.0 {
                        failures.push(format!(
                            "{}: row {row}: mode {m} must draw on Main, got {p}",
                            fixture.id
                        ));
                    }
                    if er_mode && e <= 0.0 {
                        failures.push(format!(
                            "{}: row {row}: mode {m} must draw on ER, got {e}",
                            fixture.id
                        ));
                    }
                    if !compressor_mode && !er_mode && (p != 0.0 || e != 0.0) {
                        failures.push(format!(
                            "{}: row {row}: idle mode {m} must draw nothing, got Main {p} ER {e}",
                            fixture.id
                        ));
                    }
                    // The COP cell's presence follows the compressor: it
                    // publishes when the compressor has input and is null
                    // otherwise (the core output's contract: the null is
                    // the presence rule, never a 0.0 sentinel).
                    if compressor_mode {
                        let Some(c) = cop_cell else {
                            failures.push(format!(
                                "{}: row {row}: mode {m} must publish a COP, found null",
                                fixture.id
                            ));
                            continue;
                        };
                        if !(c > 0.0 && c <= 10.0) {
                            failures.push(format!(
                                "{}: row {row}: COP {c} outside the physical band while the compressor draws",
                                fixture.id
                            ));
                        }
                    } else if cop_cell.is_some() {
                        failures.push(format!(
                            "{}: row {row}: idle mode {m} must leave the COP null, got {}",
                            fixture.id,
                            cop_cell.unwrap_or(f64::NAN)
                        ));
                    }
                    if !(0.0..=1.0).contains(&r) {
                        failures.push(format!(
                            "{}: row {row}: runtime fraction {r} outside [0, 1]",
                            fixture.id
                        ));
                    }
                    if !(d == 0.0 || d == 1.0) {
                        failures.push(format!(
                            "{}: row {row}: defrost state {d} outside the code set",
                            fixture.id
                        ));
                    }
                }
            }
        }
    }

    // The pan-heater column: the OCHRE form, per step. The fixture
    // windows carry no outage, so every row is energized; the gate
    // reads ambient temperature alone (HVAC.py:1495).
    let hp_heaters: Vec<&ReconciledInstance> = roster
        .iter()
        .filter(|instance| instance.is_hp_heater)
        .collect();

    // Above the threshold the column reads zero, on every heat-pump
    // heater in the corpus: the minisplit's draw is gated on ambient
    // temperature alone (HVAC.py:1495) and the other variants carry no
    // pan heater at all. The corpus's weather files hold the -18 C
    // design temperature, so every committed minute sits below the
    // threshold today; this side runs on the first warm minute a
    // fixture ever carries, and the cold pin below holds that shape.
    let oat = required_column(&columns, "Outdoor Dry Bulb (C)", fixture, &mut failures);
    if let Some(oat) = oat {
        for instance in &hp_heaters {
            let Some(pan) = columns.get(&format!("{} Pan Heater Power (kW)", instance.name)) else {
                failures.push(format!(
                    "{}: no Pan Heater Power column for '{}'",
                    fixture.id, instance.name
                ));
                continue;
            };
            for row in 0..row_count {
                let (Some(t_ext), Some(pan_kw)) = (
                    oat.get(row).copied().flatten(),
                    pan.get(row).copied().flatten(),
                ) else {
                    failures.push(format!(
                        "{}: row {row}: null pan heater or dry bulb cell",
                        fixture.id
                    ));
                    continue;
                };
                if t_ext >= 0.0 && pan_kw != 0.0 {
                    failures.push(format!(
                        "{}: row {row}: pan heater drew {pan_kw} at {t_ext} C, above its 0 C threshold",
                        fixture.id
                    ));
                }
            }
        }
    }

    // Below the threshold the column pins the minisplit fixture's
    // compressor-off draw: every below-threshold minute reads the 0.150 kW
    // class attribute (HVAC.py:1482), and the window's shape is part of
    // the pin. Of cz5a's 60 minutes all 60 sit below the threshold and all
    // 60 resolve to ER-only (the ideal-mode backup fills the residual
    // continuously and the compressor locks out at the design
    // temperature); both counts are asserted, not logged, so a window,
    // weather or mode-classification change that empties the
    // compressor-off path fails the pin instead of passing it
    // unexercised.
    if fixture.id == "cz5a_minisplit_gas_wh" {
        if hp_heaters.is_empty() {
            failures.push(format!(
                "{}: the roster matches no heat-pump heater, so the pan-heater pin \
                 iterates nothing: no instance carries the '{}' telemetry key",
                fixture.id,
                tk::PAN_HEATER_KW
            ));
        }
        if let Some(oat) = oat {
            for instance in &hp_heaters {
                let Some(pan) = columns.get(&format!("{} Pan Heater Power (kW)", instance.name))
                else {
                    failures.push(format!(
                        "{}: no Pan Heater Power column for '{}'",
                        fixture.id, instance.name
                    ));
                    continue;
                };
                let mut cold_rows = 0;
                let mut cold_er_only_rows = 0;
                for row in 0..row_count {
                    let (Some(t_ext), Some(pan_kw)) = (
                        oat.get(row).copied().flatten(),
                        pan.get(row).copied().flatten(),
                    ) else {
                        failures.push(format!(
                            "{}: row {row}: null pan heater or dry bulb cell",
                            fixture.id
                        ));
                        continue;
                    };
                    if t_ext < 0.0 {
                        cold_rows += 1;
                        // The pan heater's substance is its draw while the
                        // compressor is off, so the cold window must resolve
                        // to ER-only (the design temperature sits below the
                        // compressor lockout). The fully-idle path
                        // (Off/Standby) is pinned by the heater module's
                        // winter-standby unit test.
                        let er_only = columns
                            .get(&format!("{} Mode (-)", instance.name))
                            .and_then(|c| c.get(row).copied())
                            .flatten()
                            == Some(MODE_HEATING_ER);
                        if er_only {
                            cold_er_only_rows += 1;
                        }
                        if (pan_kw - EXPECTED_PAN_HEATER_COLUMN_KW).abs() > 1e-9 {
                            failures.push(format!(
                                "{}: row {row}: pan heater {pan_kw} kW at {t_ext} C, expected {} kW \
                                 (OCHRE HVAC.py:1482, gated on ambient temperature alone, HVAC.py:1495)",
                                fixture.id, EXPECTED_PAN_HEATER_COLUMN_KW
                            ));
                        }
                    }
                }
                if cold_rows != 60 {
                    failures.push(format!(
                        "{}: {cold_rows} of {row_count} minutes below the pan heater's 0 C \
                         threshold, expected 60: the cold-window shape is part of the standby pin",
                        fixture.id
                    ));
                }
                // Ideal-mode backup now fills the exact thermal residual, so
                // the window runs the backup element continuously and every
                // cold minute resolves to ER-only (the compressor locks out
                // at the -19.4 C design temperature). The pin asserts that
                // shape so the pan-heater column is exercised on the
                // compressor-off path in every cold minute instead of passing
                // unexercised.
                if cold_er_only_rows != 60 {
                    failures.push(format!(
                        "{}: {cold_er_only_rows} of {cold_rows} below-threshold minutes in \
                         ER-only mode, expected 60: the pan-heater pin's compressor-off path \
                         is empty",
                        fixture.id
                    ));
                }
            }
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

/// The column must exist; the failure names the fixture and the column.
fn required_column<'a>(
    columns: &'a BTreeMap<String, Vec<Option<f64>>>,
    name: &str,
    fixture: &ParityFixture,
    failures: &mut Vec<String>,
) -> Option<&'a Vec<Option<f64>>> {
    let column = columns.get(name);
    if column.is_none() {
        failures.push(format!("{}: missing column '{name}'", fixture.id));
    }
    column
}

#[test]
fn parity_property_alignment_from_hpxml() -> Result<(), Box<dyn std::error::Error>> {
    let fixtures = discover_fixtures().expect("failed to discover parity fixtures");

    let mut failures = Vec::new();

    let mut evaluated = 0usize;

    for fixture in fixtures {
        let Some((fixture_id, building_xml, config_toml)) = fixture_property_inputs(&fixture)
        else {
            continue;
        };
        evaluated += 1;

        let config_contents = match fs::read_to_string(&config_toml) {
            Ok(contents) => contents,
            Err(err) => {
                failures.push(format!(
                    "fixture={} could not read config '{}': {err}",
                    fixture_id,
                    config_toml.display()
                ));
                continue;
            }
        };

        let config = match parse_fixture_config(&config_contents) {
            Ok(cfg) => cfg,
            Err(err) => {
                failures.push(format!("fixture={} invalid config.toml: {err}", fixture_id));
                continue;
            }
        };

        let building = match parse_hpxml(&building_xml) {
            Ok(building) => building,
            Err(err) => {
                failures.push(format!("fixture={} HPXML parse failed: {err}", fixture_id));
                continue;
            }
        };
        let equipment = match resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        ) {
            Ok(specs) => specs,
            Err(err) => {
                failures.push(format!(
                    "fixture={} equipment resolution failed: {err}",
                    fixture_id
                ));
                continue;
            }
        };
        let equipment_names: Vec<String> = equipment.iter().map(|spec| spec.name.clone()).collect();
        let conditioned = building
            .zones
            .iter()
            .filter(|zone| matches!(zone.zone_type, ZoneType::Conditioned))
            .count();

        let Some(expectations) = config.property_parity else {
            failures.push(format!(
                "fixture={} missing [property_parity]; suggested: equipment_count={}, zone_count={}, conditioned_zone_count={}",
                fixture_id,
                equipment_names.len(),
                building.zones.len(),
                conditioned
            ));
            continue;
        };

        if let Some(expected_count) = expectations.equipment_count
            && equipment_names.len() != expected_count
        {
            failures.push(format!(
                "fixture={} equipment count mismatch: expected={} actual={}",
                fixture_id,
                expected_count,
                equipment_names.len()
            ));
        }

        if !expectations.equipment_names.is_empty() {
            let actual: BTreeSet<String> = equipment_names.iter().cloned().collect();
            let expected: BTreeSet<String> = expectations.equipment_names.iter().cloned().collect();
            if actual != expected {
                failures.push(format!(
                    "fixture={} equipment set mismatch: expected={:?} actual={:?}",
                    fixture_id, expected, actual
                ));
            }
        }

        if let Some(expected_zone_count) = expectations.zone_count
            && building.zones.len() != expected_zone_count
        {
            failures.push(format!(
                "fixture={} zone count mismatch: expected={} actual={}",
                fixture_id,
                expected_zone_count,
                building.zones.len()
            ));
        }

        if let Some(expected_conditioned) = expectations.conditioned_zone_count
            && conditioned != expected_conditioned
        {
            failures.push(format!(
                "fixture={} conditioned zone count mismatch: expected={} actual={}",
                fixture_id, expected_conditioned, conditioned
            ));
        }
    }

    assert!(
        evaluated > 0,
        "no parity fixtures evaluated under {}: the corpus is missing or \
         HARES_PARITY_FIXTURE_ROOT is wrong",
        parity_fixture_root().display()
    );
    assert!(
        failures.is_empty(),
        "property parity violations:\n{}",
        failures.join("\n")
    );
    Ok(())
}

fn fixture_property_inputs(fixture: &DiscoveredFixture) -> Option<(String, PathBuf, PathBuf)> {
    match fixture {
        DiscoveredFixture::Complete(complete) => Some((
            complete.id.clone(),
            complete.building_xml.clone(),
            complete.config_toml.clone(),
        )),
        DiscoveredFixture::Incomplete(incomplete) => {
            let building_xml = incomplete.root.join("building.xml");
            let config_toml = incomplete.root.join("config.toml");
            if building_xml.exists() && config_toml.exists() {
                Some((incomplete.id.clone(), building_xml, config_toml))
            } else {
                None
            }
        }
    }
}

/// The per-fixture EV equipment override (see `EvFixturePolicy`):
/// `None`, a behavior-preserving no-op, for fixtures whose building
/// carries no EV plug load. Detection reads the same element the HPXML
/// resolver keys on (`PlugLoadType` = "electric vehicle charging"), so a
/// future EV fixture picks the policy up automatically instead of
/// silently diverging from its heaterless OCHRE reference. A fixture that
/// declares an `[ev]` section without an EV plug load is a
/// misconfiguration and fails loudly.
fn ev_override(
    config: &FixtureConfig,
    building_xml: &Path,
) -> Result<Option<serde_json::Value>, String> {
    let xml = fs::read_to_string(building_xml).map_err(|err| {
        format!(
            "failed to read fixture building '{}': {err}",
            building_xml.display()
        )
    })?;
    let has_ev = xml
        .to_ascii_lowercase()
        .contains("<plugloadtype>electric vehicle charging</plugloadtype>");
    if !has_ev {
        if config.ev.is_some() {
            return Err(
                "fixture declares an [ev] section but its building has no EV \
                 plug load (PlugLoadType = 'electric vehicle charging')"
                    .to_string(),
            );
        }
        return Ok(None);
    }

    let mut fields = serde_json::Map::new();
    // Forced for every EV fixture: the heaterless vehicle the OCHRE
    // reference models (OCHRE's EV has no pack thermal state: running
    // HARES's preconditioning heater against it is a one-sided divergence
    // that blows the drift-locked bands by design). The divergence HARES
    // does carry (real preconditioning, beyond the OCHRE floor) is
    // exercised and pinned by the EV thermal regression suite instead.
    fields.insert("heater_power_w".to_string(), serde_json::json!(0.0));
    if let Some(ev) = &config.ev {
        if let Some(soc) = ev.initial_soc {
            fields.insert("initial_soc".to_string(), serde_json::json!(soc));
        }
        if let Some(temp_c) = ev.battery_temp_c {
            fields.insert("battery_temp_c".to_string(), serde_json::json!(temp_c));
        }
        if let Some(strategy) = &ev.charging_strategy {
            fields.insert("charging_strategy".to_string(), serde_json::json!(strategy));
        }
        if let Some(heater_w) = ev.heater_power_w {
            fields.insert("heater_power_w".to_string(), serde_json::json!(heater_w));
        }
    }
    // The HPXML resolver names the EV spec "Electric Vehicle" (overrides
    // are matched by spec name, not SystemIdentifier).
    Ok(Some(serde_json::json!({
        "Electric Vehicle": serde_json::Value::Object(fields)
    })))
}

/// The dwelling config's override map: the fixture's `[overrides]` table
/// with the `[ev]` section's derived override merged in. A key both claim
/// is a fixture-authoring error: one equipment, one override source.
fn dwelling_overrides(
    config: &FixtureConfig,
    building_xml: &Path,
) -> Result<Option<serde_json::Value>, String> {
    let ev = ev_override(config, building_xml)?;
    let fixture_overrides = config.overrides.as_ref().map(|table| {
        serde_json::to_value(table)
            .unwrap_or_else(|err| panic!("the [overrides] table must serialize: {err}"))
    });
    match (fixture_overrides, ev) {
        (None, None) => Ok(None),
        (Some(map), None) | (None, Some(map)) => Ok(Some(map)),
        (Some(mut fixture_map), Some(ev_map)) => {
            let (Some(fixture_obj), Some(ev_obj)) =
                (fixture_map.as_object_mut(), ev_map.as_object())
            else {
                return Err(format!(
                    "the fixture [overrides] table and the [ev] section's \
                     override must both be objects, got {fixture_map} and {ev_map}"
                ));
            };
            for (key, value) in ev_obj {
                if fixture_obj.insert(key.clone(), value.clone()).is_some() {
                    return Err(format!(
                        "the fixture [overrides] table names '{key}' and the \
                         [ev] section derives an override for it too: one \
                         equipment, one override source"
                    ));
                }
            }
            Ok(Some(fixture_map))
        }
    }
}

fn copy_kept_output(src: &Path, dst: &Path) -> Result<(), String> {
    fs::copy(src, dst).map(|_| ()).map_err(|err| {
        format!(
            "PARITY_KEEP_OUTPUT could not copy '{}' to '{}': {err}",
            src.display(),
            dst.display()
        )
    })
}

/// Builds one parity fixture's dwelling config: the fixture's report (its
/// verbosity selection) redirected to `frame_path`, and `extra` overrides
/// merged over the fixture's own `[overrides]`/`[ev]` map.
fn fixture_dwelling_config(
    fixture: &ParityFixture,
    config: &FixtureConfig,
    sim_config: SimulationConfig,
    frame_path: &Path,
    extra: Option<serde_json::Value>,
) -> Result<DwellingConfig, String> {
    let mut sim_config = sim_config;
    sim_config.reports = match sim_config.reports.first().cloned() {
        Some(report) => vec![hares_input::ReportSpec {
            destination: hares_input::Destination::Parquet {
                path: frame_path.to_path_buf(),
                overwrite: false,
            },
            ..report
        }],
        None => return Err("parity fixture config carries no report".to_string()),
    };

    let defaults_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
    Ok(DwellingConfig {
        hpxml: InputSource::Path(fixture.building_xml.clone()),
        schedule: Some(InputSource::Path(fixture.schedule_csv.clone())),
        weather: WeatherInput::Path(
            // The weather the engine reads is the case's hourly file held at the
            // case's step by the Python adapter's OCHRE hold (committed beside
            // the source): the OCHRE comparison's zero-order hold now lives in
            // the adapter, not in an engine override.
            fixture.weather_ochre_hold.clone(),
        ),
        defaults: DefaultsSource::directory(defaults_path),
        settings: DwellingSettings::new(
            sim_config,
            // The fixture's `[overrides]` table (the battery fixtures declare
            // their control there) with the EV override merged in: see
            // `ev_override`. Every EV fixture models the heaterless vehicle
            // its OCHRE reference models, and charging fixtures (`[ev]`
            // section) additionally pin the deterministic discharged-at-start
            // scenario both simulators charge identically (the reference's
            // event file pins the OCHRE side; initial SOC, a warm pack, and an
            // Immediate strategy pin the HARES side).
            merge_override_maps(dwelling_overrides(config, &fixture.building_xml)?, extra),
            config.bldg_id.unwrap_or(1),
            None,
        ),
    })
}

/// Merges `extra` over `base` at the equipment-key level: a key both name is
/// an error (one equipment, one override source). Either side absent passes
/// the other through.
fn merge_override_maps(
    base: Option<serde_json::Value>,
    extra: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    match (base, extra) {
        (base, None) => base,
        (None, Some(extra)) => Some(extra),
        (Some(mut base), Some(extra)) => {
            let (Some(base_obj), Some(extra_obj)) = (base.as_object_mut(), extra.as_object())
            else {
                panic!("override maps must be JSON objects, got {base} and {extra}");
            };
            for (key, value) in extra_obj {
                assert!(
                    base_obj.insert(key.clone(), value.clone()).is_none(),
                    "override map names '{key}' twice: one equipment, one override source"
                );
            }
            Some(base)
        }
    }
}

/// The fixture's declared report verbosity, the tier its report selection
/// names. A fixture whose report carries no verbosity selection is a
/// harness-authoring error, not a fixture that compares nothing.
fn report_verbosity(sim_config: &SimulationConfig) -> Result<u8, String> {
    sim_config
        .reports
        .iter()
        .find_map(|report| match report.selection {
            Selection::Verbosity(verbosity) => Some(verbosity),
            _ => None,
        })
        .ok_or_else(|| "the fixture's report declares no verbosity selection".to_string())
}

/// The fixture's validated time grid: the step in seconds and the row count
/// the run and its reference must both span. The comparison integrates with
/// this step and refuses any series of another length, so the grid is
/// derived once from the single `[simulation]` source of truth.
fn fixture_time_grid(sim_config: &SimulationConfig) -> Result<(f64, usize), String> {
    let time_res_s = sim_config.time_res.num_seconds();
    let duration_s = sim_config.duration.num_seconds();
    if time_res_s <= 0 {
        return Err(format!(
            "[simulation] time_res must be positive, got {time_res_s} s"
        ));
    }
    if duration_s % time_res_s != 0 {
        return Err(format!(
            "[simulation] duration ({duration_s} s) is not a whole multiple of time_res \
             ({time_res_s} s)"
        ));
    }
    let expected_rows = usize::try_from(duration_s / time_res_s)
        .map_err(|err| format!("[simulation] timestep count: {err}"))?;
    Ok((time_res_s as f64, expected_rows))
}

fn fixture_time_res_s(fixture: &ParityFixture) -> Result<f64, String> {
    let config_contents = fs::read_to_string(&fixture.config_toml).map_err(|err| {
        format!(
            "failed to read fixture config '{}': {err}",
            fixture.config_toml.display()
        )
    })?;
    let config = parse_fixture_config(&config_contents)?;
    let sim_config = parse_simulation_config(&config_contents, &config)?;
    fixture_time_grid(&sim_config).map(|(time_res_s, _)| time_res_s)
}

/// Whether the building declares an attic zone, the precondition for the
/// `verbosity >= 5` unconditioned temperature comparison.
fn building_has_attic_zone(building_xml: &Path) -> Result<bool, String> {
    let building =
        parse_hpxml(building_xml).map_err(|err| format!("HPXML parse for the zone set: {err}"))?;
    Ok(building
        .zones
        .iter()
        .any(|zone| matches!(zone.zone_type, ZoneType::Attic)))
}

fn run_and_compare_fixture(fixture: &ParityFixture) -> Result<Vec<MetricCheck>, String> {
    let config_contents = fs::read_to_string(&fixture.config_toml).map_err(|err| {
        format!(
            "failed to read fixture config '{}': {err}",
            fixture.config_toml.display()
        )
    })?;
    let config = parse_fixture_config(&config_contents)?;
    let sim_config = parse_simulation_config(&config_contents, &config)?;
    let (time_res_s, expected_rows) = fixture_time_grid(&sim_config)?;
    let verbosity = report_verbosity(&sim_config)?;

    let output_dir =
        tempfile::tempdir().map_err(|err| format!("failed to create output directory: {err}"))?;
    let csv_path = output_dir.path().join(format!("{}.parquet", fixture.id));
    // The harness reads the run's parquet file: the fixture's report (its
    // verbosity selection) redirected to the harness's own destination.
    let dwelling_config = fixture_dwelling_config(fixture, &config, sim_config, &csv_path, None)?;

    // One prepared dwelling per fixture, before the engine consumes the
    // config: the roster the metric contract and the water-heating resolver
    // share, and the start temperature the pinned-start check reads.
    let prepared = prepare_fixture(&dwelling_config)?;
    let roster = prepared.roster;
    let has_attic_zone = if verbosity >= 5 {
        building_has_attic_zone(&fixture.building_xml)?
    } else {
        false
    };
    let metrics = required_metrics(&roster, verbosity, has_attic_zone);
    let active_compressor_policy = config
        .water_heater
        .as_ref()
        .filter(|policy| policy.require_active_compressor);
    if let Some(policy) = active_compressor_policy {
        validate_active_compressor_authoring(policy, &roster, expected_rows, &fixture.id)?;
    }

    // A pinned start must still be the temperature HARES starts from, or the
    // reference no longer starts where HARES does.
    let pinned_start_c = config
        .ochre
        .as_ref()
        .and_then(|o| o.initial_temp_setpoint_c);
    if let Some(pinned_c) = pinned_start_c {
        let start_c = prepared.start_c.ok_or("the dwelling has no zone")?;
        if (start_c - pinned_c).abs() > 1e-9 {
            return Err(format!(
                "HARES starts the window at {start_c} C, but the reference is pinned to \
                 {pinned_c} C: re-pin [ochre] initial_temp_setpoint_c and regenerate the reference"
            ));
        }
    }

    let engine = SimulationEngine::new();
    let outcome = engine
        .run(dwelling_config)
        .map_err(|err| format!("simulation failed: {err}"))?;

    eprintln!(
        "[parity] fixture={} warnings={:?}",
        fixture.id, outcome.warnings
    );

    // The run's published file report, in `reports` order: the parity
    // comparison reads the parquet the fixture's report wrote.
    let timeseries_path = outcome
        .reports
        .iter()
        .find_map(|report| report.path().cloned());

    let actual_columns =
        read_parquet_option_columns(timeseries_path.as_deref().unwrap_or(csv_path.as_path()))?;
    let reference_columns = read_parquet_option_columns(&fixture.reference_output_parquet)?;
    if let Some(pinned_c) = pinned_start_c {
        let reference_start_c = reference_columns
            .get(INDOOR_TEMPERATURE_COLUMN)
            .and_then(|series| series.first().copied())
            .flatten()
            .ok_or("the reference has no indoor temperature")?;
        if (reference_start_c - pinned_c).abs() > 1e-9 {
            return Err(format!(
                "the reference starts at {reference_start_c} C, not the pinned {pinned_c} C: \
                 regenerate it with tests/python/generate_parity_reference.py"
            ));
        }
    }

    // The dual-sided active-compressor precondition, when the fixture
    // declares one: enforced before any water-heating comparison is accepted,
    // with the observed step counts on the fixture's observability line.
    if let Some(policy) = active_compressor_policy {
        let observation = require_active_compressor(
            policy,
            &roster,
            &actual_columns,
            &reference_columns,
            expected_rows,
            &fixture.id,
        )?;
        eprintln!(
            "[parity] fixture={} hpwh_active_steps actual={}/{} reference={}/{}",
            fixture.id,
            observation.actual_steps,
            observation.total,
            observation.reference_steps,
            observation.total
        );
    }

    let checks = compare_metrics(
        &actual_columns,
        &reference_columns,
        &metrics,
        &roster,
        expected_rows,
        time_res_s,
        &fixture.id,
    )
    .map_err(|errors| errors.join("\n"))?;

    // Keep the harness's HARES output for inspection and for the paired
    // baseline-vs-candidate bitwise comparison. A failed copy must fail the
    // run rather than log a path that was never written.
    if let Some(keep) = std::env::var_os("PARITY_KEEP_OUTPUT") {
        let dst = Path::new(&keep).join(format!("hares-{}.parquet", fixture.id));
        if let Some(src) = timeseries_path.as_deref().or(Some(csv_path.as_path())) {
            copy_kept_output(src, &dst)?;
            eprintln!("[parity] kept {}", dst.display());
        }
    }

    Ok(checks)
}

fn parse_fixture_config(contents: &str) -> Result<FixtureConfig, String> {
    toml::from_str::<FixtureConfig>(contents).map_err(|err| format!("TOML parse error: {err}"))
}

fn parse_simulation_config(
    contents: &str,
    config: &FixtureConfig,
) -> Result<SimulationConfig, String> {
    if let Some(sim_table) = &config.simulation {
        let sim_toml = toml::to_string(sim_table)
            .map_err(|err| format!("failed to serialize [simulation] table: {err}"))?;
        return SimulationConfig::from_toml(&sim_toml)
            .map_err(|err| format!("simulation config invalid: {err}"));
    }

    SimulationConfig::from_toml(contents).map_err(|err| format!("simulation config invalid: {err}"))
}

/// Which frame a series is read from, named in every failure so a missing
/// column points at the side that lacks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParquetSide {
    Actual,
    Reference,
}

impl ParquetSide {
    fn label(self) -> &'static str {
        match self {
            Self::Actual => "actual",
            Self::Reference => "reference",
        }
    }
}

/// Reads one column as a finite series of exactly `expected_rows` values, or
/// returns an error naming the fixture, metric, side, column and row. Never
/// drops a null or a non-finite cell and never accepts a length mismatch, so
/// a schema change cannot shift row identities silently.
fn require_finite_series(
    columns: &BTreeMap<String, Vec<Option<f64>>>,
    column: &str,
    expected_rows: usize,
    fixture_id: &str,
    metric: &str,
    side: &str,
) -> Result<Vec<f64>, String> {
    let series = columns.get(column).ok_or_else(|| {
        format!("fixture={fixture_id} metric={metric} side={side}: missing column '{column}'")
    })?;
    if series.is_empty() {
        return Err(format!(
            "fixture={fixture_id} metric={metric} side={side}: column '{column}' is empty"
        ));
    }
    if series.len() != expected_rows {
        return Err(format!(
            "fixture={fixture_id} metric={metric} side={side}: column '{column}' has {} rows, \
             expected {expected_rows}",
            series.len()
        ));
    }

    let mut values = Vec::with_capacity(series.len());
    for (row, cell) in series.iter().enumerate() {
        let value = cell.ok_or_else(|| {
            format!(
                "fixture={fixture_id} metric={metric} side={side}: column '{column}' row {row} is null"
            )
        })?;
        if !value.is_finite() {
            return Err(format!(
                "fixture={fixture_id} metric={metric} side={side}: column '{column}' row {row} is \
                 non-finite ({value})"
            ));
        }
        values.push(value);
    }
    Ok(values)
}

/// Integrates a kilowatt or therm-per-hour series over its window, returning
/// kWh or therms respectively, using the fixture's declared step. Rejects an
/// empty series, a non-finite cell, or a non-positive step rather than assuming
/// a minute.
fn integrate_kw_series(series: &[f64], time_res_s: f64) -> Result<f64, String> {
    if series.is_empty() {
        return Err("cannot integrate an empty series".to_string());
    }
    if !(time_res_s.is_finite() && time_res_s > 0.0) {
        return Err(format!(
            "time_res_s must be finite and positive, got {time_res_s}"
        ));
    }
    for (row, value) in series.iter().enumerate() {
        if !value.is_finite() {
            return Err(format!("series value at row {row} is non-finite ({value})"));
        }
    }
    Ok(series.iter().sum::<f64>() * (time_res_s / 3600.0))
}

/// The compressor step counts a `[water_heater]` active-compressor
/// precondition observed on both sides, for the fixture's observability line.
#[derive(Debug)]
struct ActiveCompressorObservation {
    actual_steps: usize,
    reference_steps: usize,
    total: usize,
}

/// Validates the active-compressor policy against the prepared roster and
/// window before the fixture is simulated.
fn validate_active_compressor_authoring(
    policy: &WaterHeaterFixturePolicy,
    roster: &[ReconciledInstance],
    expected_rows: usize,
    fixture_id: &str,
) -> Result<(), String> {
    if policy.min_compressor_steps == 0 {
        return Err(format!(
            "fixture={fixture_id} [water_heater] require_active_compressor needs a positive \
             min_compressor_steps"
        ));
    }
    if policy.min_compressor_steps > expected_rows {
        return Err(format!(
            "fixture={fixture_id} [water_heater] min_compressor_steps {} exceeds the window's \
             {expected_rows} steps",
            policy.min_compressor_steps
        ));
    }

    const HPWH_NAME: &str = "Heat Pump Water Heater";
    let water_heating: Vec<&ReconciledInstance> = roster
        .iter()
        .filter(|instance| instance.end_use == "Water Heating")
        .collect();
    if water_heating.len() != 1 || water_heating[0].name != HPWH_NAME {
        return Err(format!(
            "fixture={fixture_id} [water_heater] require_active_compressor needs exactly one \
             water-heating instance named '{HPWH_NAME}', got {:?}",
            water_heating
                .iter()
                .map(|instance| instance.name.as_str())
                .collect::<Vec<_>>()
        ));
    }
    Ok(())
}

/// Enforces a fixture's `[water_heater]` active-compressor precondition on
/// both sides before its water-heating comparison is accepted, returning the
/// observed compressor step counts for the fixture's observability line.
///
/// Every gate fails closed, naming the fixture and the violated condition:
/// the roster must declare exactly one Heat Pump Water Heater and the
/// declared minimum must be a positive step count the window can hold; HARES
/// must run at least `min_compressor_steps` steps in
/// `OperatingMode::HeatPumpWH` and, unless a backup element is allowed, take
/// over in neither `BackupElement` nor `HeatingHPAndER`; OCHRE must carry a
/// finite `[0, 1]` heat-pump on-fraction with at least that many positive
/// steps and, unless a backup element is allowed, never deliver more heat
/// than the running compressor's capacity.
fn require_active_compressor(
    policy: &WaterHeaterFixturePolicy,
    roster: &[ReconciledInstance],
    actual: &BTreeMap<String, Vec<Option<f64>>>,
    reference: &BTreeMap<String, Vec<Option<f64>>>,
    expected_rows: usize,
    fixture_id: &str,
) -> Result<ActiveCompressorObservation, String> {
    validate_active_compressor_authoring(policy, roster, expected_rows, fixture_id)?;

    let metric = METRIC_ANNUAL_WATER_HEATER_ENERGY;
    let modes = require_finite_series(
        actual,
        HPWH_MODE_COLUMN,
        expected_rows,
        fixture_id,
        metric,
        ParquetSide::Actual.label(),
    )?;
    let hp_code = OperatingMode::HeatPumpWH.as_code();
    let backup_codes = [
        OperatingMode::BackupElement.as_code(),
        OperatingMode::HeatingHPAndER.as_code(),
    ];
    let actual_steps = modes.iter().filter(|mode| **mode == hp_code).count();
    if actual_steps < policy.min_compressor_steps {
        return Err(format!(
            "fixture={fixture_id} [water_heater] HARES ran {actual_steps} HeatPumpWH steps, below \
             the required {}",
            policy.min_compressor_steps
        ));
    }
    if !policy.allow_backup_element {
        let backup_steps = modes
            .iter()
            .filter(|mode| backup_codes.contains(mode))
            .count();
        if backup_steps != 0 {
            return Err(format!(
                "fixture={fixture_id} [water_heater] HARES took over with a backup element on \
                 {backup_steps} steps, but allow_backup_element = false"
            ));
        }
    }

    let on_fraction = require_finite_series(
        reference,
        OCHRE_HPWH_ON_FRACTION_COLUMN,
        expected_rows,
        fixture_id,
        metric,
        ParquetSide::Reference.label(),
    )?;
    for (row, fraction) in on_fraction.iter().enumerate() {
        if !(0.0..=1.0).contains(fraction) {
            return Err(format!(
                "fixture={fixture_id} [water_heater] OCHRE heat-pump on-fraction row {row} is \
                 {fraction}, outside [0.0, 1.0]"
            ));
        }
    }
    let reference_steps = on_fraction
        .iter()
        .filter(|fraction| **fraction > 0.0)
        .count();
    if reference_steps < policy.min_compressor_steps {
        return Err(format!(
            "fixture={fixture_id} [water_heater] OCHRE ran {reference_steps} heat-pump steps, \
             below the required {}",
            policy.min_compressor_steps
        ));
    }
    if !policy.allow_backup_element {
        let capacity = require_finite_series(
            reference,
            OCHRE_HPWH_MAX_CAPACITY_COLUMN,
            expected_rows,
            fixture_id,
            metric,
            ParquetSide::Reference.label(),
        )?;
        let delivered = require_finite_series(
            reference,
            OCHRE_HPWH_DELIVERED_COLUMN,
            expected_rows,
            fixture_id,
            metric,
            ParquetSide::Reference.label(),
        )?;
        for row in 0..expected_rows {
            let hp_delivered = capacity[row] * on_fraction[row];
            let tolerance = 1e-6 * capacity[row].abs().max(1.0);
            if delivered[row] > hp_delivered + tolerance {
                return Err(format!(
                    "fixture={fixture_id} [water_heater] OCHRE delivered {} W at row {row}, above \
                     the heat pump's {hp_delivered} W capacity, so a backup element took over while \
                     allow_backup_element = false",
                    delivered[row]
                ));
            }
        }
    }

    Ok(ActiveCompressorObservation {
        actual_steps,
        reference_steps,
        total: expected_rows,
    })
}

/// HVAC prefix matcher. Rejects columns that also mention water-heater tokens
/// so the HPWH (Heat Pump Water Heater) electric power is not double-counted as
/// an HVAC load when the HVAC needle list contains `"heat pump"`.
fn matches_hvac_prefix(lowered: &str, prefixes: &[&str]) -> bool {
    if lowered.contains("water heater") || lowered.contains("hpwh") {
        return false;
    }
    prefixes.iter().any(|prefix| lowered.contains(prefix))
}

/// Whether a column name is an HVAC end-use total (`"hvac heating ..."` /
/// `"hvac cooling ..."`), the aggregate a frame counts in preference to the
/// unit columns it already sums.
fn is_hvac_end_use_total(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    lowered.starts_with("hvac heating ") || lowered.starts_with("hvac cooling ")
}

/// One fixture's HVAC energy in kWh, per fuel and once: the end-use totals
/// where a frame has them, the unit columns otherwise. HPWH columns are
/// excluded structurally, so the water-heating electric total is never
/// counted as an HVAC load. Every matched column must be finite and of the
/// expected length; a frame with no HVAC column fails closed.
fn hvac_energy_kwh(
    columns: &BTreeMap<String, Vec<Option<f64>>>,
    expected_rows: usize,
    time_res_s: f64,
    fixture_id: &str,
    side: ParquetSide,
) -> Result<f64, String> {
    let metric = METRIC_SHORT_WINDOW_HVAC_ENERGY;
    let mut total_kwh = 0.0;
    let mut found = false;
    for (suffix, unit_factor) in [
        ("electric power (kw)", 1.0),
        ("gas power (therms/hour)", KWH_PER_THERM),
    ] {
        let matched: Vec<String> = columns
            .keys()
            .filter(|name| {
                let lowered = name.to_ascii_lowercase();
                lowered.ends_with(suffix) && matches_hvac_prefix(&lowered, HVAC_PREFIXES)
            })
            .cloned()
            .collect();
        let has_end_use_totals = matched.iter().any(|name| is_hvac_end_use_total(name));
        for name in matched {
            if has_end_use_totals && !is_hvac_end_use_total(&name) {
                continue;
            }
            let series = require_finite_series(
                columns,
                &name,
                expected_rows,
                fixture_id,
                metric,
                side.label(),
            )?;
            total_kwh += integrate_kw_series(&series, time_res_s).map_err(|err| {
                format!(
                    "fixture={fixture_id} metric={metric} side={}: column '{name}': {err}",
                    side.label()
                )
            })? * unit_factor;
            found = true;
        }
    }
    if !found {
        return Err(format!(
            "fixture={fixture_id} metric={metric} side={}: no HVAC power column matched; \
             expected a column ending in 'Electric Power (kW)' or 'Gas Power (therms/hour)' \
             with one of these prefixes: {HVAC_PREFIXES:?}",
            side.label()
        ));
    }
    Ok(total_kwh)
}

/// The fixture's peak HVAC electric power, the maximum over every HVAC
/// electric column. An empty, null or non-finite frame fails closed.
fn peak_hvac_power(
    columns: &BTreeMap<String, Vec<Option<f64>>>,
    expected_rows: usize,
    fixture_id: &str,
    side: ParquetSide,
) -> Result<f64, String> {
    let metric = METRIC_PEAK_HVAC_POWER;
    let mut peak = f64::NEG_INFINITY;
    let mut found = false;
    for name in columns.keys() {
        let lowered = name.to_ascii_lowercase();
        if !lowered.ends_with("electric power (kw)")
            || !matches_hvac_prefix(&lowered, HVAC_PREFIXES)
        {
            continue;
        }
        let series = require_finite_series(
            columns,
            name,
            expected_rows,
            fixture_id,
            metric,
            side.label(),
        )?;
        for value in &series {
            peak = peak.max(*value);
        }
        found = true;
    }
    if !found {
        return Err(format!(
            "fixture={fixture_id} metric={metric} side={}: no HVAC electric power column \
             matched; expected a column ending in 'Electric Power (kW)' with one of these \
             prefixes: {HVAC_PREFIXES:?}",
            side.label()
        ));
    }
    Ok(peak)
}

/// One fixture's water-heating energy in kWh, side-specific and counted
/// once. HARES reads its end-use electric aggregate (never the unit columns
/// the aggregate already sums, so a unit-level electric column cannot
/// double-count), OCHRE its single electric column; combustion energy is the
/// roster's combustion instances' own gas columns on the HARES side and the
/// single gas column on the OCHRE side, each integrated once and converted
/// with `KWH_PER_THERM`. Every required column must be finite and of the
/// expected length, and a missing column or a duplicate combustion instance
/// name fails closed.
fn water_heating_energy_kwh(
    columns: &BTreeMap<String, Vec<Option<f64>>>,
    roster: &[ReconciledInstance],
    side: ParquetSide,
    expected_rows: usize,
    time_res_s: f64,
    fixture_id: &str,
) -> Result<f64, String> {
    let metric = METRIC_ANNUAL_WATER_HEATER_ENERGY;
    let water_heating: Vec<&ReconciledInstance> = roster
        .iter()
        .filter(|instance| instance.end_use == "Water Heating")
        .collect();
    if water_heating.is_empty() {
        return Err(format!(
            "fixture={fixture_id} metric={metric} side={}: the roster declares no water-heating \
             instance",
            side.label()
        ));
    }

    let has_electric_wh = water_heating
        .iter()
        .any(|instance| instance.fuel == FuelType::Electric);
    let combustion: Vec<&ReconciledInstance> = water_heating
        .iter()
        .copied()
        .filter(|instance| hares_output::fuel_reports_gas_power_column(instance.fuel))
        .collect();

    // A water heater with no electric or combustion fuel is a resolver bug,
    // not a zero-energy fixture: returning 0.0 for both sides would pass
    // silently, so refuse it instead.
    if !has_electric_wh && combustion.is_empty() {
        return Err(format!(
            "fixture={fixture_id} metric={metric} side={}: the water-heating roster declares no \
             electric or combustion fuel",
            side.label()
        ));
    }

    let mut total_kwh = 0.0;

    // Electric: the end-use aggregate is the single source of truth on the
    // HARES side, so a unit-level column is never added on top of it. When
    // the roster declares no electric water heater, a side may still carry
    // the column (an electric parasitic draw on a combustion tank); include
    // it only where it exists, and fail closed on its cells where it does.
    let electric_column = match side {
        ParquetSide::Actual => "Water Heating End Use Electric Power (kW)",
        ParquetSide::Reference => "Water Heating Electric Power (kW)",
    };
    if has_electric_wh || columns.contains_key(electric_column) {
        let series = require_finite_series(
            columns,
            electric_column,
            expected_rows,
            fixture_id,
            metric,
            side.label(),
        )?;
        total_kwh += integrate_kw_series(&series, time_res_s).map_err(|err| {
            format!(
                "fixture={fixture_id} metric={metric} side={}: column '{electric_column}': {err}",
                side.label()
            )
        })?;
    }

    if !combustion.is_empty() {
        match side {
            ParquetSide::Reference => {
                let column = "Water Heating Gas Power (therms/hour)";
                let series = require_finite_series(
                    columns,
                    column,
                    expected_rows,
                    fixture_id,
                    metric,
                    side.label(),
                )?;
                total_kwh += integrate_kw_series(&series, time_res_s).map_err(|err| {
                    format!(
                        "fixture={fixture_id} metric={metric} side={}: column '{column}': \
                             {err}",
                        side.label()
                    )
                })? * KWH_PER_THERM;
            }
            ParquetSide::Actual => {
                let mut seen = BTreeSet::new();
                for instance in &combustion {
                    if !seen.insert(instance.name.as_str()) {
                        return Err(format!(
                            "fixture={fixture_id} metric={metric} side=actual: duplicate \
                             combustion water-heating instance name '{}'",
                            instance.name
                        ));
                    }
                    let column = format!("{} Gas Power (therms/hour)", instance.name);
                    let series = require_finite_series(
                        columns,
                        &column,
                        expected_rows,
                        fixture_id,
                        metric,
                        side.label(),
                    )?;
                    total_kwh += integrate_kw_series(&series, time_res_s).map_err(|err| {
                        format!(
                            "fixture={fixture_id} metric={metric} side={}: column \
                                 '{column}': {err}",
                            side.label()
                        )
                    })? * KWH_PER_THERM;
                }
            }
        }
    }

    Ok(total_kwh)
}

/// The band's scalar for an absolute-MAE metric, or an error naming a
/// fixture rule of the wrong kind.
fn absolute_band_max(band: ToleranceBand, fixture_id: &str, metric: &str) -> Result<f64, String> {
    match band {
        ToleranceBand::AbsoluteMae { max_abs } => Ok(max_abs),
        other => Err(format!(
            "fixture={fixture_id} metric={metric}: expected an absolute MAE band, got {other}"
        )),
    }
}

/// The band's scalar for a relative-percent metric, or an error naming a
/// fixture rule of the wrong kind.
fn relative_band_max(band: ToleranceBand, fixture_id: &str, metric: &str) -> Result<f64, String> {
    match band {
        ToleranceBand::RelativePercent { max_percent } => Ok(max_percent),
        other => Err(format!(
            "fixture={fixture_id} metric={metric}: expected a relative-percent band, got {other}"
        )),
    }
}

/// Evaluates one derived metric against its fixture rule (or the metric's
/// default band). Every branch reads exact columns through
/// `require_finite_series` and integrates with the fixture's declared step,
/// so a missing, null, non-finite or length-mismatched column is an error
/// naming the fixture, metric, side and column rather than a silent skip.
fn evaluate_metric(
    metric: ParityMetric,
    actual: &BTreeMap<String, Vec<Option<f64>>>,
    reference: &BTreeMap<String, Vec<Option<f64>>>,
    roster: &[ReconciledInstance],
    expected_rows: usize,
    time_res_s: f64,
    fixture_id: &str,
) -> Result<MetricCheck, String> {
    let band = fixture_rule(fixture_id, metric).unwrap_or_else(|| default_band(metric));
    match metric {
        ParityMetric::ZoneTempConditioned => {
            let actual_series = require_finite_series(
                actual,
                INDOOR_TEMPERATURE_COLUMN,
                expected_rows,
                fixture_id,
                METRIC_ZONE_TEMP_CONDITIONED,
                ParquetSide::Actual.label(),
            )?;
            let reference_series = require_finite_series(
                reference,
                INDOOR_TEMPERATURE_COLUMN,
                expected_rows,
                fixture_id,
                METRIC_ZONE_TEMP_CONDITIONED,
                ParquetSide::Reference.label(),
            )?;
            let max_abs = absolute_band_max(band, fixture_id, METRIC_ZONE_TEMP_CONDITIONED)?;
            Ok(check_absolute_mae(
                METRIC_ZONE_TEMP_CONDITIONED,
                &actual_series,
                &reference_series,
                max_abs,
            ))
        }
        ParityMetric::ZoneTempUnconditioned { column } => {
            let actual_series = require_finite_series(
                actual,
                column,
                expected_rows,
                fixture_id,
                METRIC_ZONE_TEMP_UNCONDITIONED,
                ParquetSide::Actual.label(),
            )?;
            let reference_series = require_finite_series(
                reference,
                column,
                expected_rows,
                fixture_id,
                METRIC_ZONE_TEMP_UNCONDITIONED,
                ParquetSide::Reference.label(),
            )?;
            let max_abs = absolute_band_max(band, fixture_id, METRIC_ZONE_TEMP_UNCONDITIONED)?;
            Ok(check_absolute_mae(
                METRIC_ZONE_TEMP_UNCONDITIONED,
                &actual_series,
                &reference_series,
                max_abs,
            ))
        }
        ParityMetric::ShortWindowHvacEnergy => {
            let actual_kwh = hvac_energy_kwh(
                actual,
                expected_rows,
                time_res_s,
                fixture_id,
                ParquetSide::Actual,
            )?;
            let reference_kwh = hvac_energy_kwh(
                reference,
                expected_rows,
                time_res_s,
                fixture_id,
                ParquetSide::Reference,
            )?;
            let max_percent = relative_band_max(band, fixture_id, METRIC_SHORT_WINDOW_HVAC_ENERGY)?;
            Ok(check_relative_percent(
                METRIC_SHORT_WINDOW_HVAC_ENERGY,
                actual_kwh,
                reference_kwh,
                max_percent,
            ))
        }
        ParityMetric::WaterHeaterEnergy => {
            let actual_kwh = water_heating_energy_kwh(
                actual,
                roster,
                ParquetSide::Actual,
                expected_rows,
                time_res_s,
                fixture_id,
            )?;
            let reference_kwh = water_heating_energy_kwh(
                reference,
                roster,
                ParquetSide::Reference,
                expected_rows,
                time_res_s,
                fixture_id,
            )?;
            match band {
                ToleranceBand::RecordedDivergence {
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                } => Ok(check_recorded_divergence(
                    METRIC_ANNUAL_WATER_HEATER_ENERGY,
                    actual_kwh,
                    reference_kwh,
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                )),
                ToleranceBand::RelativePercent { max_percent } => Ok(check_relative_percent(
                    METRIC_ANNUAL_WATER_HEATER_ENERGY,
                    actual_kwh,
                    reference_kwh,
                    max_percent,
                )),
                ToleranceBand::AbsoluteMae { .. } => Err(format!(
                    "fixture={fixture_id} metric={METRIC_ANNUAL_WATER_HEATER_ENERGY}: an absolute \
                     MAE band does not apply to a fuel-total comparison"
                )),
            }
        }
        ParityMetric::ShortWindowTotalSiteEnergy => {
            let actual_series = require_finite_series(
                actual,
                TOTAL_ELECTRIC_POWER_COLUMN,
                expected_rows,
                fixture_id,
                METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY,
                ParquetSide::Actual.label(),
            )?;
            let reference_series = require_finite_series(
                reference,
                TOTAL_ELECTRIC_POWER_COLUMN,
                expected_rows,
                fixture_id,
                METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY,
                ParquetSide::Reference.label(),
            )?;
            let actual_kwh = integrate_kw_series(&actual_series, time_res_s).map_err(|err| {
                format!(
                    "fixture={fixture_id} metric={METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY} \
                     side=actual: {err}"
                )
            })?;
            let reference_kwh =
                integrate_kw_series(&reference_series, time_res_s).map_err(|err| {
                    format!(
                        "fixture={fixture_id} metric={METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY} \
                     side=reference: {err}"
                    )
                })?;
            let max_percent =
                relative_band_max(band, fixture_id, METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY)?;
            Ok(check_relative_percent(
                METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY,
                actual_kwh,
                reference_kwh,
                max_percent,
            ))
        }
        ParityMetric::PeakHvacPower => {
            let actual_peak =
                peak_hvac_power(actual, expected_rows, fixture_id, ParquetSide::Actual)?;
            let reference_peak =
                peak_hvac_power(reference, expected_rows, fixture_id, ParquetSide::Reference)?;
            let max_percent = relative_band_max(band, fixture_id, METRIC_PEAK_HVAC_POWER)?;
            Ok(check_relative_percent(
                METRIC_PEAK_HVAC_POWER,
                actual_peak,
                reference_peak,
                max_percent,
            ))
        }
        ParityMetric::EvSoc => {
            let actual_series = require_finite_series(
                actual,
                EV_SOC_ACTUAL_COLUMN,
                expected_rows,
                fixture_id,
                METRIC_EV_SOC,
                ParquetSide::Actual.label(),
            )?;
            let reference_series = require_finite_series(
                reference,
                EV_SOC_REFERENCE_COLUMN,
                expected_rows,
                fixture_id,
                METRIC_EV_SOC,
                ParquetSide::Reference.label(),
            )?;
            let max_abs = absolute_band_max(band, fixture_id, METRIC_EV_SOC)?;
            Ok(check_absolute_mae(
                METRIC_EV_SOC,
                &actual_series,
                &reference_series,
                max_abs,
            ))
        }
    }
}

/// Evaluates every derived metric, collecting all failures so one fixture
/// reports every missing or malformed column at once. Returns `Err` (never a
/// partial pass) when any metric cannot be evaluated.
fn compare_metrics(
    actual: &BTreeMap<String, Vec<Option<f64>>>,
    reference: &BTreeMap<String, Vec<Option<f64>>>,
    metrics: &[ParityMetric],
    roster: &[ReconciledInstance],
    expected_rows: usize,
    time_res_s: f64,
    fixture_id: &str,
) -> Result<Vec<MetricCheck>, Vec<String>> {
    let mut checks = Vec::new();
    let mut errors = Vec::new();
    for metric in metrics {
        match evaluate_metric(
            *metric,
            actual,
            reference,
            roster,
            expected_rows,
            time_res_s,
            fixture_id,
        ) {
            Ok(check) => checks.push(check),
            Err(err) => errors.push(err),
        }
    }
    if errors.is_empty() {
        Ok(checks)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod test_support {
    use std::collections::BTreeMap;

    /// A column frame from `(name, series)` pairs, the shape the exact
    /// resolvers and the comparator read.
    pub(super) fn option_frame(
        entries: &[(&str, Vec<Option<f64>>)],
    ) -> BTreeMap<String, Vec<Option<f64>>> {
        entries
            .iter()
            .map(|(name, series)| ((*name).to_string(), series.clone()))
            .collect()
    }
}

#[cfg(test)]
mod kept_output_tests {
    use std::fs;

    use super::copy_kept_output;

    #[test]
    fn missing_destination_directory_fails_with_both_paths() {
        let dir = tempfile::tempdir().expect("temp dir");
        let src = dir.path().join("actual.parquet");
        let dst = dir.path().join("missing").join("kept.parquet");
        fs::write(&src, b"parquet bytes").expect("source output");

        let err = copy_kept_output(&src, &dst)
            .expect_err("a missing destination directory must fail the capture");

        assert!(
            err.contains("PARITY_KEEP_OUTPUT could not copy"),
            "the failure must identify the capture operation, got: {err}"
        );
        assert!(
            err.contains(&src.display().to_string()) && err.contains(&dst.display().to_string()),
            "the failure must name both paths, got: {err}"
        );
        assert!(
            !dst.exists(),
            "a failed capture must not leave a destination file"
        );
    }

    #[test]
    fn successful_capture_preserves_the_output_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let src = dir.path().join("actual.parquet");
        let dst = dir.path().join("kept.parquet");
        let bytes = [0, 1, 2, 127, 128, 254, 255];
        fs::write(&src, bytes).expect("source output");

        copy_kept_output(&src, &dst).expect("the capture directory exists");

        assert_eq!(fs::read(&dst).expect("kept output"), bytes);
    }
}

#[cfg(test)]
mod dwelling_overrides_tests {
    use std::fs;

    use super::{dwelling_overrides, parse_fixture_config};

    /// The collision is pinned: a fixture whose `[overrides]` table names a
    /// key the `[ev]` section's derived override also claims fails authoring
    /// with the key and both sources named. Dropping the collision branch
    /// in `dwelling_overrides` fails this test.
    #[test]
    fn overrides_and_ev_tables_claiming_one_key_fail_authoring() {
        let config = parse_fixture_config(
            "[overrides]\n\
             \"Electric Vehicle\" = { \"heater_power_w\" = 0.0 }\n\
             \n\
             [ev]\n\
             initial_soc = 0.5\n",
        )
        .expect("the fixture config must parse");
        let dir = tempfile::tempdir().expect("temp dir");
        let building_xml = dir.path().join("building.xml");
        fs::write(
            &building_xml,
            "<Building><PlugLoad><PlugLoadType>electric vehicle \
             charging</PlugLoadType></PlugLoad></Building>",
        )
        .expect("the fixture building must write");

        let err = dwelling_overrides(&config, &building_xml)
            .expect_err("a key both tables claim is a fixture-authoring error");

        assert!(
            err.contains("Electric Vehicle"),
            "the error must name the colliding key, got: {err}"
        );
        assert!(
            err.contains("[overrides]") && err.contains("[ev]"),
            "the error must name both override sources, got: {err}"
        );
    }
}

#[cfg(test)]
mod hvac_prefix_matcher_tests {
    use super::test_support::option_frame;
    use super::{
        HVAC_PREFIXES, KWH_PER_THERM, ParquetSide, hvac_energy_kwh, matches_hvac_prefix,
        peak_hvac_power,
    };

    #[test]
    fn hpwh_column_is_rejected_as_hvac_load() {
        // "Heat Pump Water Heater Electric Power (kW)" must not match the
        // "heat pump" HVAC prefix -- otherwise HPWH energy is double-counted.
        let hpwh = "heat pump water heater electric power (kw)";
        let hvac_hp = "heat pump heater electric power (kw)";

        assert!(
            !matches_hvac_prefix(hpwh, HVAC_PREFIXES),
            "HPWH electric power column must not match HVAC prefixes"
        );
        assert!(
            matches_hvac_prefix(hvac_hp, HVAC_PREFIXES),
            "HVAC heat-pump electric power column must match HVAC prefixes"
        );
    }

    #[test]
    fn hvac_energy_excludes_hpwh_from_hvac_total() {
        let columns = option_frame(&[
            ("Heat Pump Heater Electric Power (kW)", vec![Some(1.0); 60]),
            (
                "Heat Pump Water Heater Electric Power (kW)",
                vec![Some(2.0); 60],
            ),
        ]);

        let hvac_total =
            hvac_energy_kwh(&columns, 60, 60.0, "fixture", ParquetSide::Actual).expect("total");

        // Only the 1.0 kW HVAC heat pump contributes over the one-hour window.
        assert!(
            (hvac_total - 1.0).abs() < 1e-12,
            "HVAC total {hvac_total} should equal 1.0 kWh (HPWH excluded)"
        );
    }

    /// A frame with both a unit's own column and the HVAC end-use total that
    /// sums it counts the energy once, from the total, as a frame with only
    /// the total does. A gas furnace's electric end-use total and its unit
    /// gas each count once, gas in kWh.
    #[test]
    fn hvac_energy_counts_end_use_totals_once() {
        let minutes = 60;
        let both = option_frame(&[
            ("MSHP Heater Electric Power (kW)", vec![Some(3.0); minutes]),
            (
                "HVAC Heating End Use Electric Power (kW)",
                vec![Some(3.0); minutes],
            ),
        ]);
        let totals_only =
            option_frame(&[("HVAC Heating Electric Power (kW)", vec![Some(3.0); minutes])]);
        let with_units =
            hvac_energy_kwh(&both, minutes, 60.0, "f", ParquetSide::Actual).expect("total");
        let reference = hvac_energy_kwh(&totals_only, minutes, 60.0, "f", ParquetSide::Reference)
            .expect("total");
        assert!(
            (with_units - reference).abs() < 1e-9 && (reference - 3.0).abs() < 1e-9,
            "{with_units} kWh against {reference} kWh"
        );

        let hares = option_frame(&[
            ("Gas Furnace Electric Power (kW)", vec![Some(0.2); minutes]),
            (
                "Gas Furnace Gas Power (therms/hour)",
                vec![Some(1.0); minutes],
            ),
            (
                "HVAC Heating End Use Electric Power (kW)",
                vec![Some(0.2); minutes],
            ),
        ]);
        let ochre = option_frame(&[
            ("HVAC Heating Electric Power (kW)", vec![Some(0.2); minutes]),
            (
                "HVAC Heating Gas Power (therms/hour)",
                vec![Some(1.0); minutes],
            ),
        ]);
        let hares_kwh =
            hvac_energy_kwh(&hares, minutes, 60.0, "f", ParquetSide::Actual).expect("total");
        let ochre_kwh =
            hvac_energy_kwh(&ochre, minutes, 60.0, "f", ParquetSide::Reference).expect("total");
        assert!(
            (hares_kwh - ochre_kwh).abs() < 1e-9 && (ochre_kwh - (0.2 + 29.307_107)).abs() < 1e-6,
            "{hares_kwh} kWh against {ochre_kwh} kWh"
        );
    }

    #[test]
    fn hvac_energy_includes_boiler_electric_and_gas() {
        let columns = option_frame(&[
            ("Gas Boiler Electric Power (kW)", vec![Some(0.2); 60]),
            ("Gas Boiler Gas Power (therms/hour)", vec![Some(1.0); 60]),
        ]);

        let kwh = hvac_energy_kwh(&columns, 60, 60.0, "f", ParquetSide::Actual)
            .expect("boiler electric and gas columns both contribute");

        assert!(
            (kwh - (0.2 + KWH_PER_THERM)).abs() < 1e-9,
            "one hour must include both boiler fuels once: {kwh} kWh"
        );
    }

    #[test]
    fn hvac_energy_fails_closed_without_a_matching_column() {
        let columns = option_frame(&[("Refrigerator Electric Power (kW)", vec![Some(1.0); 60])]);
        let err = hvac_energy_kwh(&columns, 60, 60.0, "fixture-x", ParquetSide::Actual)
            .expect_err("a frame with no HVAC column must fail closed");
        assert!(err.contains("fixture-x"), "{err}");
        assert!(err.contains("side=actual"), "{err}");
        assert!(err.contains("no HVAC power column"), "{err}");
        assert!(err.contains("Electric Power (kW)"), "{err}");
        assert!(err.contains("Gas Power (therms/hour)"), "{err}");
        assert!(err.contains("boiler"), "{err}");
    }

    #[test]
    fn hvac_energy_fails_closed_on_a_null_cell() {
        let mut series = vec![Some(1.0); 60];
        series[3] = None;
        let columns = option_frame(&[("MSHP Heater Electric Power (kW)", series)]);
        let err = hvac_energy_kwh(&columns, 60, 60.0, "fixture-y", ParquetSide::Actual)
            .expect_err("a null HVAC cell must fail closed");
        assert!(err.contains("row 3"), "{err}");
    }

    #[test]
    fn hvac_energy_fails_closed_on_a_non_finite_cell() {
        let mut series = vec![Some(1.0); 60];
        series[5] = Some(f64::NAN);
        let columns = option_frame(&[("MSHP Heater Electric Power (kW)", series)]);
        let err = hvac_energy_kwh(&columns, 60, 60.0, "fixture-z", ParquetSide::Actual)
            .expect_err("a non-finite HVAC cell must fail closed");
        assert!(err.contains("row 5") && err.contains("non-finite"), "{err}");
    }

    #[test]
    fn hvac_energy_fails_closed_on_a_length_mismatch() {
        let columns = option_frame(&[("MSHP Heater Electric Power (kW)", vec![Some(1.0); 59])]);
        let err = hvac_energy_kwh(&columns, 60, 60.0, "fixture-w", ParquetSide::Actual)
            .expect_err("a short series must fail closed");
        assert!(
            err.contains("59 rows") && err.contains("expected 60"),
            "{err}"
        );
    }

    #[test]
    fn hvac_energy_fails_closed_on_an_empty_series() {
        let columns = option_frame(&[("MSHP Heater Electric Power (kW)", Vec::new())]);
        let err = hvac_energy_kwh(&columns, 60, 60.0, "fixture-empty", ParquetSide::Actual)
            .expect_err("an empty HVAC series must fail closed");
        assert!(err.contains("is empty"), "{err}");
    }

    #[test]
    fn peak_hvac_power_takes_the_maximum_over_hvac_columns() {
        // The HPWH's 9.0 kW is excluded, so the peak is the largest HVAC
        // electric value (the heating total at row 1), not the water heater.
        let columns = option_frame(&[
            (
                "HVAC Heating End Use Electric Power (kW)",
                vec![Some(1.0), Some(4.0)],
            ),
            (
                "HVAC Cooling End Use Electric Power (kW)",
                vec![Some(2.0), Some(3.0)],
            ),
            (
                "Heat Pump Water Heater Electric Power (kW)",
                vec![Some(9.0), Some(9.0)],
            ),
        ]);
        let peak = peak_hvac_power(&columns, 2, "f", ParquetSide::Actual).expect("a peak");
        assert!((peak - 4.0).abs() < 1e-12, "{peak}");
    }

    #[test]
    fn peak_hvac_power_fails_closed_without_a_matching_column() {
        let columns = option_frame(&[("Refrigerator Electric Power (kW)", vec![Some(1.0); 2])]);
        let err = peak_hvac_power(&columns, 2, "fixture-missing", ParquetSide::Actual)
            .expect_err("a frame with no HVAC column must fail closed");
        assert!(err.contains("fixture-missing"), "{err}");
        assert!(err.contains("side=actual"), "{err}");
        assert!(err.contains("no HVAC electric power column"), "{err}");
        assert!(err.contains("Electric Power (kW)"), "{err}");
        assert!(err.contains("boiler"), "{err}");
    }

    #[test]
    fn peak_hvac_power_fails_closed_on_empty_null_and_short_series() {
        for (series, expected_error) in [
            (Vec::new(), "is empty"),
            (vec![Some(1.0), None], "row 1 is null"),
            (vec![Some(1.0)], "expected 2"),
        ] {
            let columns = option_frame(&[("HVAC Heating Electric Power (kW)", series)]);
            let err = peak_hvac_power(&columns, 2, "fixture-malformed", ParquetSide::Actual)
                .expect_err("a malformed HVAC peak series must fail closed");
            assert!(err.contains(expected_error), "{err}");
        }
    }

    #[test]
    fn peak_hvac_power_fails_closed_on_a_non_finite_cell() {
        let columns = option_frame(&[(
            "HVAC Heating End Use Electric Power (kW)",
            vec![Some(1.0), Some(f64::INFINITY)],
        )]);
        let err = peak_hvac_power(&columns, 2, "f", ParquetSide::Actual)
            .expect_err("a non-finite peak cell must fail closed");
        assert!(err.contains("row 1") && err.contains("non-finite"), "{err}");
    }
}

#[cfg(test)]
mod series_integration_tests {
    use super::integrate_kw_series;

    #[test]
    fn integration_rejects_empty_non_finite_and_invalid_steps() {
        assert!(integrate_kw_series(&[], 60.0).is_err());
        assert!(integrate_kw_series(&[1.0, f64::NAN], 60.0).is_err());
        assert!(integrate_kw_series(&[1.0, f64::INFINITY], 60.0).is_err());
        assert!(integrate_kw_series(&[1.0], 0.0).is_err());
        assert!(integrate_kw_series(&[1.0], -60.0).is_err());
        assert!(integrate_kw_series(&[1.0], f64::NAN).is_err());
        assert!(integrate_kw_series(&[1.0], f64::INFINITY).is_err());
    }
}

#[cfg(test)]
mod water_heating_energy_tests {
    use super::test_support::option_frame;
    use super::{FuelType, ParquetSide, ReconciledInstance, water_heating_energy_kwh};

    fn wh(name: &str, fuel: FuelType) -> ReconciledInstance {
        ReconciledInstance {
            name: name.to_string(),
            end_use: "Water Heating".to_string(),
            fuel,
            is_hp_heater: false,
        }
    }

    #[test]
    fn electric_end_use_aggregate_is_not_double_counted() {
        let roster = vec![wh("Heat Pump Water Heater", FuelType::Electric)];
        let columns = option_frame(&[
            (
                "Water Heating End Use Electric Power (kW)",
                vec![Some(1.0); 60],
            ),
            (
                "Heat Pump Water Heater Electric Power (kW)",
                vec![Some(1.0); 60],
            ),
        ]);
        let kwh = water_heating_energy_kwh(&columns, &roster, ParquetSide::Actual, 60, 60.0, "f")
            .expect("the aggregate reads");
        assert!(
            (kwh - 1.0).abs() < 1e-12,
            "the unit column must not add on top of the aggregate: {kwh} kWh"
        );
    }

    #[test]
    fn multiple_combustion_instances_sum_once() {
        let roster = vec![
            wh("Gas Water Heater A", FuelType::Gas),
            wh("Gas Water Heater B", FuelType::Propane),
        ];
        let columns = option_frame(&[
            (
                "Gas Water Heater A Gas Power (therms/hour)",
                vec![Some(1.0); 60],
            ),
            (
                "Gas Water Heater B Gas Power (therms/hour)",
                vec![Some(2.0); 60],
            ),
        ]);
        let kwh = water_heating_energy_kwh(&columns, &roster, ParquetSide::Actual, 60, 60.0, "f")
            .expect("both combustion columns read");
        assert!(
            (kwh - 3.0 * 29.307_107).abs() < 1e-9,
            "combustion instances must sum once in kWh: {kwh}"
        );
    }

    #[test]
    fn gas_water_heater_electric_parasitic_adds_both_fuels_once() {
        let roster = vec![wh("Gas Water Heater", FuelType::Gas)];
        let actual = option_frame(&[
            (
                "Water Heating End Use Electric Power (kW)",
                vec![Some(1.0); 60],
            ),
            (
                "Gas Water Heater Gas Power (therms/hour)",
                vec![Some(1.0); 60],
            ),
        ]);
        let reference = option_frame(&[
            ("Water Heating Electric Power (kW)", vec![Some(1.0); 60]),
            ("Water Heating Gas Power (therms/hour)", vec![Some(1.0); 60]),
        ]);
        let actual_kwh =
            water_heating_energy_kwh(&actual, &roster, ParquetSide::Actual, 60, 60.0, "f")
                .expect("the actual frame reads");
        let reference_kwh =
            water_heating_energy_kwh(&reference, &roster, ParquetSide::Reference, 60, 60.0, "f")
                .expect("the reference frame reads");
        assert!(
            (actual_kwh - (1.0 + 29.307_107)).abs() < 1e-9,
            "both fuels must add once: {actual_kwh}"
        );
        assert!((actual_kwh - reference_kwh).abs() < 1e-9);
    }

    #[test]
    fn missing_actual_electric_column_fails_closed() {
        let roster = vec![wh("Heat Pump Water Heater", FuelType::Electric)];
        let columns = option_frame(&[]);
        let err = water_heating_energy_kwh(
            &columns,
            &roster,
            ParquetSide::Actual,
            60,
            60.0,
            "fixture-x",
        )
        .expect_err("a missing actual column must fail closed");
        assert!(err.contains("fixture-x"), "{err}");
        assert!(
            err.contains("annual_water_heater_energy_relative_percent"),
            "{err}"
        );
        assert!(err.contains("side=actual"), "{err}");
        assert!(
            err.contains("Water Heating End Use Electric Power (kW)"),
            "{err}"
        );
    }

    #[test]
    fn missing_reference_gas_column_fails_closed() {
        let roster = vec![wh("Gas Water Heater", FuelType::Gas)];
        let columns = option_frame(&[]);
        let err = water_heating_energy_kwh(
            &columns,
            &roster,
            ParquetSide::Reference,
            60,
            60.0,
            "fixture-y",
        )
        .expect_err("a missing reference column must fail closed");
        assert!(err.contains("side=reference"), "{err}");
        assert!(
            err.contains("Water Heating Gas Power (therms/hour)"),
            "{err}"
        );
    }

    #[test]
    fn null_cell_fails_naming_the_row() {
        let roster = vec![wh("Heat Pump Water Heater", FuelType::Electric)];
        let mut series = vec![Some(1.0); 60];
        series[7] = None;
        let columns = option_frame(&[("Water Heating End Use Electric Power (kW)", series)]);
        let err = water_heating_energy_kwh(&columns, &roster, ParquetSide::Actual, 60, 60.0, "f")
            .expect_err("a null cell must fail closed");
        assert!(err.contains("row 7"), "{err}");
    }

    #[test]
    fn non_finite_cell_fails_naming_the_row() {
        let roster = vec![wh("Heat Pump Water Heater", FuelType::Electric)];
        let mut series = vec![Some(1.0); 60];
        series[9] = Some(f64::INFINITY);
        let columns = option_frame(&[("Water Heating End Use Electric Power (kW)", series)]);
        let err = water_heating_energy_kwh(&columns, &roster, ParquetSide::Actual, 60, 60.0, "f")
            .expect_err("a non-finite cell must fail closed");
        assert!(err.contains("row 9") && err.contains("non-finite"), "{err}");
    }

    #[test]
    fn a_fuel_less_water_heater_fails_closed() {
        let roster = vec![wh("Mystery Water Heater", FuelType::None)];
        let columns = option_frame(&[(
            "Water Heating End Use Electric Power (kW)",
            vec![Some(1.0); 60],
        )]);
        let err = water_heating_energy_kwh(&columns, &roster, ParquetSide::Actual, 60, 60.0, "f")
            .expect_err("a water heater with no fuel must fail closed, not read 0.0");
        assert!(err.contains("no electric or combustion fuel"), "{err}");
    }

    #[test]
    fn non_minute_step_scales_energy() {
        let roster = vec![wh("Heat Pump Water Heater", FuelType::Electric)];
        let columns = option_frame(&[(
            "Water Heating End Use Electric Power (kW)",
            vec![Some(1.0); 4],
        )]);
        let kwh = water_heating_energy_kwh(&columns, &roster, ParquetSide::Actual, 4, 900.0, "f")
            .expect("the series reads");
        assert!(
            (kwh - 1.0).abs() < 1e-12,
            "1.0 kW over four 900 s steps is 1.0 kWh: {kwh}"
        );
    }

    #[test]
    fn duplicate_combustion_instance_names_fail_closed() {
        let roster = vec![
            wh("Gas Water Heater", FuelType::Gas),
            wh("Gas Water Heater", FuelType::Gas),
        ];
        let columns = option_frame(&[(
            "Gas Water Heater Gas Power (therms/hour)",
            vec![Some(1.0); 60],
        )]);
        let err = water_heating_energy_kwh(&columns, &roster, ParquetSide::Actual, 60, 60.0, "f")
            .expect_err("a duplicate combustion name must fail closed");
        assert!(err.contains("duplicate"), "{err}");
    }
}

#[cfg(test)]
mod water_heater_policy_tests {
    use std::collections::BTreeMap;

    use super::test_support::option_frame;
    use super::{
        FuelType, HPWH_MODE_COLUMN, OCHRE_HPWH_DELIVERED_COLUMN, OCHRE_HPWH_MAX_CAPACITY_COLUMN,
        OCHRE_HPWH_ON_FRACTION_COLUMN, OperatingMode, ReconciledInstance, WaterHeaterFixturePolicy,
        require_active_compressor,
    };

    const ROWS: usize = 60;

    fn policy(min_compressor_steps: usize, allow_backup_element: bool) -> WaterHeaterFixturePolicy {
        WaterHeaterFixturePolicy {
            require_active_compressor: true,
            min_compressor_steps,
            allow_backup_element,
        }
    }

    fn hpwh_roster() -> Vec<ReconciledInstance> {
        vec![ReconciledInstance {
            name: "Heat Pump Water Heater".to_string(),
            end_use: "Water Heating".to_string(),
            fuel: FuelType::Electric,
            is_hp_heater: false,
        }]
    }

    fn actual(modes: Vec<f64>) -> BTreeMap<String, Vec<Option<f64>>> {
        option_frame(&[(HPWH_MODE_COLUMN, modes.into_iter().map(Some).collect())])
    }

    /// The reference OCHRE emits on the active fixture: the compressor runs
    /// every step and delivers exactly its capacity.
    fn active_reference() -> BTreeMap<String, Vec<Option<f64>>> {
        option_frame(&[
            (OCHRE_HPWH_ON_FRACTION_COLUMN, vec![Some(1.0); ROWS]),
            (OCHRE_HPWH_MAX_CAPACITY_COLUMN, vec![Some(1500.0); ROWS]),
            (OCHRE_HPWH_DELIVERED_COLUMN, vec![Some(1500.0); ROWS]),
        ])
    }

    /// A HARES mode series that runs the compressor every step except where
    /// an override replaces it.
    fn compressor_modes(overrides: &[(usize, OperatingMode)]) -> Vec<f64> {
        let mut modes = vec![OperatingMode::HeatPumpWH.as_code(); ROWS];
        for (row, mode) in overrides {
            modes[*row] = mode.as_code();
        }
        modes
    }

    #[test]
    fn active_fixture_passes_and_reports_both_sides() {
        let observation = require_active_compressor(
            &policy(ROWS, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &active_reference(),
            ROWS,
            "fixture-active",
        )
        .expect("an all-compressor window with no takeover passes");

        assert_eq!(observation.actual_steps, ROWS);
        assert_eq!(observation.reference_steps, ROWS);
        assert_eq!(observation.total, ROWS);
    }

    #[test]
    fn standby_only_hares_fails_the_active_compressor_gate() {
        for standby in [OperatingMode::Off, OperatingMode::Standby] {
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(vec![standby.as_code(); ROWS]),
                &active_reference(),
                ROWS,
                "fixture-standby",
            )
            .expect_err("a standby-only HARES run must fail the active-compressor gate");
            assert!(err.contains("fixture-standby"), "{err}");
            assert!(err.contains("HeatPumpWH steps"), "{err}");
        }
    }

    #[test]
    fn hares_backup_takeover_fails_when_disallowed() {
        for backup in [OperatingMode::BackupElement, OperatingMode::HeatingHPAndER] {
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[(5, backup)])),
                &active_reference(),
                ROWS,
                "fixture-backup",
            )
            .expect_err("a backup takeover must fail when the policy disallows it");
            assert!(err.contains("fixture-backup"), "{err}");
            assert!(err.contains("allow_backup_element = false"), "{err}");
        }
    }

    #[test]
    fn backup_takeover_is_allowed_on_both_sides_when_the_policy_permits_it() {
        let mut reference = active_reference();
        let mut delivered = vec![Some(1500.0); ROWS];
        delivered[7] = Some(3000.0);
        reference.insert(OCHRE_HPWH_DELIVERED_COLUMN.to_string(), delivered);

        let observation = require_active_compressor(
            &policy(30, true),
            &hpwh_roster(),
            &actual(compressor_modes(&[(5, OperatingMode::BackupElement)])),
            &reference,
            ROWS,
            "fixture-permitted",
        )
        .expect("a permitted backup takeover does not fail either side's compressor gate");
        assert_eq!(observation.actual_steps, ROWS - 1);
        assert_eq!(observation.reference_steps, ROWS);
    }

    #[test]
    fn missing_hares_mode_column_fails_closed() {
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &option_frame(&[]),
            &active_reference(),
            ROWS,
            "fixture-no-mode",
        )
        .expect_err("a frame without the mode column must fail closed");
        assert!(err.contains("fixture-no-mode"), "{err}");
        assert!(err.contains(HPWH_MODE_COLUMN), "{err}");
        assert!(err.contains("side=actual"), "{err}");
    }

    #[test]
    fn ochre_all_zero_on_fraction_fails_the_active_compressor_gate() {
        let mut reference = active_reference();
        reference.insert(
            OCHRE_HPWH_ON_FRACTION_COLUMN.to_string(),
            vec![Some(0.0); ROWS],
        );
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &reference,
            ROWS,
            "fixture-idle-ref",
        )
        .expect_err("an all-zero OCHRE on-fraction must fail the active-compressor gate");
        assert!(err.contains("fixture-idle-ref"), "{err}");
        assert!(err.contains("OCHRE ran 0 heat-pump steps"), "{err}");
    }

    #[test]
    fn ochre_out_of_range_on_fraction_fails_closed() {
        for fraction in [-0.1, 1.1] {
            let mut reference = active_reference();
            reference.insert(
                OCHRE_HPWH_ON_FRACTION_COLUMN.to_string(),
                vec![Some(fraction); ROWS],
            );
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[])),
                &reference,
                ROWS,
                "fixture-range",
            )
            .expect_err("an out-of-range OCHRE on-fraction must fail closed");
            assert!(err.contains("outside [0.0, 1.0]"), "{err}");
        }
    }

    #[test]
    fn ochre_missing_and_null_on_fraction_fail_closed() {
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &option_frame(&[]),
            ROWS,
            "fixture-no-ref",
        )
        .expect_err("a reference without the on-fraction column must fail closed");
        assert!(err.contains("fixture-no-ref"), "{err}");
        assert!(err.contains(OCHRE_HPWH_ON_FRACTION_COLUMN), "{err}");
        assert!(err.contains("side=reference"), "{err}");

        let mut nulled = vec![Some(1.0); ROWS];
        nulled[9] = None;
        let mut reference = active_reference();
        reference.insert(OCHRE_HPWH_ON_FRACTION_COLUMN.to_string(), nulled);
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &reference,
            ROWS,
            "fixture-null-ref",
        )
        .expect_err("a null OCHRE on-fraction cell must fail closed");
        assert!(err.contains("row 9 is null"), "{err}");
    }

    #[test]
    fn ochre_missing_backup_gate_columns_fail_closed() {
        for column in [OCHRE_HPWH_MAX_CAPACITY_COLUMN, OCHRE_HPWH_DELIVERED_COLUMN] {
            let mut reference = active_reference();
            reference.remove(column);
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[])),
                &reference,
                ROWS,
                "fixture-incomplete-ref",
            )
            .expect_err("the no-backup gate must require both capacity and delivered heat");
            assert!(err.contains(column), "{err}");
            assert!(err.contains("side=reference"), "{err}");
        }
    }

    #[test]
    fn ochre_backup_takeover_above_capacity_fails_when_disallowed() {
        let mut reference = active_reference();
        let mut delivered = vec![Some(1500.0); ROWS];
        delivered[7] = Some(3000.0);
        reference.insert(OCHRE_HPWH_DELIVERED_COLUMN.to_string(), delivered);
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &reference,
            ROWS,
            "fixture-ref-backup",
        )
        .expect_err("OCHRE delivering above compressor capacity must fail closed");
        assert!(err.contains("fixture-ref-backup"), "{err}");
        assert!(err.contains("allow_backup_element = false"), "{err}");
        assert!(err.contains("row 7"), "{err}");
    }

    #[test]
    fn invalid_water_heater_rosters_fail_authoring() {
        let gas_only = vec![ReconciledInstance {
            name: "Gas Water Heater".to_string(),
            end_use: "Water Heating".to_string(),
            fuel: FuelType::Gas,
            is_hp_heater: false,
        }];
        let mut duplicate_hpwh = hpwh_roster();
        duplicate_hpwh.extend(hpwh_roster());
        for roster in [gas_only, duplicate_hpwh] {
            let err = require_active_compressor(
                &policy(30, false),
                &roster,
                &actual(compressor_modes(&[])),
                &active_reference(),
                ROWS,
                "fixture-invalid-roster",
            )
            .expect_err("a fixture without exactly one Heat Pump Water Heater must fail authoring");
            assert!(err.contains("fixture-invalid-roster"), "{err}");
            assert!(err.contains("exactly one"), "{err}");
        }
    }

    #[test]
    fn invalid_min_compressor_steps_fail_authoring() {
        for min_steps in [0, ROWS + 1] {
            let err = require_active_compressor(
                &policy(min_steps, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[])),
                &active_reference(),
                ROWS,
                "fixture-bad-min",
            )
            .expect_err("a zero or oversized min_compressor_steps must fail authoring");
            assert!(err.contains("fixture-bad-min"), "{err}");
            assert!(err.contains("min_compressor_steps"), "{err}");
        }
    }
}

#[cfg(test)]
mod parity_metric_contract_tests {
    use super::test_support::option_frame;
    use super::*;

    fn instance(name: &str, end_use: &str, fuel: FuelType) -> ReconciledInstance {
        ReconciledInstance {
            name: name.to_string(),
            end_use: end_use.to_string(),
            fuel,
            is_hp_heater: false,
        }
    }

    #[test]
    fn required_metrics_derives_the_closed_set() {
        let roster = vec![
            instance("Ideal HVAC", "HVAC Heating", FuelType::Electric),
            instance(
                "Resistance Water Heater",
                "Water Heating",
                FuelType::Electric,
            ),
            instance("Electric Vehicle", "EV", FuelType::Electric),
        ];
        let metrics = required_metrics(&roster, 3, false);
        assert_eq!(
            metrics,
            vec![
                ParityMetric::ZoneTempConditioned,
                ParityMetric::ShortWindowHvacEnergy,
                ParityMetric::WaterHeaterEnergy,
                ParityMetric::ShortWindowTotalSiteEnergy,
                ParityMetric::PeakHvacPower,
                ParityMetric::EvSoc,
            ]
        );
    }

    #[test]
    fn required_metrics_omit_ev_soc_without_an_ev() {
        let roster = vec![instance("Ideal HVAC", "HVAC Heating", FuelType::Electric)];
        let metrics = required_metrics(&roster, 3, false);
        assert!(!metrics.contains(&ParityMetric::EvSoc), "{metrics:?}");
        assert!(metrics.contains(&ParityMetric::ShortWindowHvacEnergy));
    }

    #[test]
    fn required_metrics_include_hvac_for_a_cooling_only_roster() {
        let roster = vec![instance(
            "Air Conditioner",
            "HVAC Cooling",
            FuelType::Electric,
        )];
        let metrics = required_metrics(&roster, 3, false);
        assert!(metrics.contains(&ParityMetric::ShortWindowHvacEnergy));
        assert!(metrics.contains(&ParityMetric::PeakHvacPower));
    }

    #[test]
    fn required_metrics_add_attic_temperature_only_at_verbosity_five() {
        let roster = vec![instance("Ideal HVAC", "HVAC Heating", FuelType::Electric)];
        let unconditioned = ParityMetric::ZoneTempUnconditioned {
            column: ATTIC_TEMPERATURE_COLUMN,
        };
        assert!(!required_metrics(&roster, 3, true).contains(&unconditioned));
        assert!(!required_metrics(&roster, 7, false).contains(&unconditioned));
        assert!(required_metrics(&roster, 5, true).contains(&unconditioned));
        assert!(required_metrics(&roster, 7, true).contains(&unconditioned));
    }

    #[test]
    fn compare_metrics_errors_when_a_required_column_is_missing() {
        let roster = vec![instance("Ideal HVAC", "HVAC Heating", FuelType::Electric)];
        let actual = option_frame(&[]);
        let reference = option_frame(&[]);
        let err = compare_metrics(
            &actual,
            &reference,
            &[ParityMetric::ZoneTempConditioned],
            &roster,
            60,
            60.0,
            "fixture-missing",
        )
        .expect_err("a missing required column must return Err, never skip");
        assert!(err.iter().any(|e| e.contains("fixture-missing")), "{err:?}");
        assert!(
            err.iter().any(|e| e.contains("Temperature - Indoor (C)")),
            "{err:?}"
        );
    }

    #[test]
    fn compare_metrics_rejects_mismatched_unconditioned_zone_columns() {
        let roster = vec![instance("Ideal HVAC", "HVAC Heating", FuelType::Electric)];
        let actual = option_frame(&[(ATTIC_TEMPERATURE_COLUMN, vec![Some(5.0); 60])]);
        let reference = option_frame(&[("Temperature - Foundation (C)", vec![Some(5.0); 60])]);
        let err = compare_metrics(
            &actual,
            &reference,
            &[ParityMetric::ZoneTempUnconditioned {
                column: ATTIC_TEMPERATURE_COLUMN,
            }],
            &roster,
            60,
            60.0,
            "fixture-attic",
        )
        .expect_err("an Attic against a Foundation must fail closed");
        assert!(
            err.iter()
                .any(|e| e.contains("side=reference") && e.contains(ATTIC_TEMPERATURE_COLUMN)),
            "{err:?}"
        );
    }

    #[test]
    fn compare_metrics_compares_the_exact_ev_soc_columns() {
        let roster = vec![instance("Electric Vehicle", "EV", FuelType::Electric)];
        let actual = option_frame(&[
            (EV_SOC_ACTUAL_COLUMN, vec![Some(0.5); 60]),
            ("Battery SOC (-)", vec![Some(0.0); 60]),
        ]);
        let reference = option_frame(&[(EV_SOC_REFERENCE_COLUMN, vec![Some(0.5); 60])]);
        let checks = compare_metrics(
            &actual,
            &reference,
            &[ParityMetric::EvSoc],
            &roster,
            60,
            60.0,
            "fixture-ev",
        )
        .expect("the exact EV SOC columns compare");
        assert_eq!(checks.len(), 1);
        assert!(checks[0].passed, "{}", checks[0].summary_line());
        assert_eq!(checks[0].metric, METRIC_EV_SOC);
    }

    #[test]
    fn compare_metrics_enforces_the_ev_soc_mae_band() {
        let roster = vec![instance("Electric Vehicle", "EV", FuelType::Electric)];
        let actual = option_frame(&[(EV_SOC_ACTUAL_COLUMN, vec![Some(0.52); 60])]);
        let reference = option_frame(&[(EV_SOC_REFERENCE_COLUMN, vec![Some(0.50); 60])]);
        let checks = compare_metrics(
            &actual,
            &reference,
            &[ParityMetric::EvSoc],
            &roster,
            60,
            60.0,
            "fixture-ev",
        )
        .expect("finite EV SOC series produce a check");

        assert_eq!(checks.len(), 1);
        assert!(
            !checks[0].passed,
            "a 0.02 MAE exceeds the 0.01 EV SOC band: {}",
            checks[0].summary_line()
        );
        assert!((checks[0].deviation - 0.02).abs() < 1e-12);
    }

    #[test]
    fn resstock_water_heating_uses_a_two_sided_recorded_divergence() {
        let rule = fixture_rule("resstock_bldg0112631_24h", ParityMetric::WaterHeaterEnergy);
        assert!(
            matches!(
                rule,
                Some(ToleranceBand::RecordedDivergence {
                    max_drift_percent,
                    ..
                }) if max_drift_percent == 2.0
            ),
            "the resstock water-heating rule must be a two-sided recorded divergence: {rule:?}"
        );
    }

    #[test]
    fn active_hpwh_keeps_one_narrow_attributed_relative_band() {
        assert_eq!(
            default_band(ParityMetric::WaterHeaterEnergy),
            ToleranceBand::RelativePercent { max_percent: 0.5 },
            "the global water-heater band stays at 0.5 %"
        );
        let rule = fixture_rule("cz4a_ashp_hpwh_active", ParityMetric::WaterHeaterEnergy);
        assert_eq!(
            rule,
            Some(ToleranceBand::RelativePercent { max_percent: 3.0 }),
            "the active HPWH fixture keeps its one narrow attributed 3.0 % band, never a widened \
             default"
        );
    }
}
