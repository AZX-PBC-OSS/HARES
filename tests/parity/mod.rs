mod corpus;
mod metrics;
mod tolerance;
mod water_heater_policy;

#[path = "../support/ochre_hold.rs"]
mod ochre_hold;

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
use hares_input::defaults::DefaultsStore;
use hares_input::{Selection, SimulationConfig, parse_hpxml, resolve_equipment};
use hares_types::{EndUse, telemetry_keys as tk};
use metrics::{
    INDOOR_TEMPERATURE_COLUMN, ReconciledInstance, compare_metrics, integrate_kw_series,
    require_finite_series, required_metrics,
};
use ochre_hold::HeldWeatherFiles;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::Deserialize;
use tolerance::MetricCheck;
use water_heater_policy::{
    WaterHeaterFixturePolicy, require_active_compressor, validate_active_compressor_authoring,
};

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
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
    /// The optional `[water_heater]` active-compressor precondition: declaring
    /// this section enables the dual-sided HPWH gate enforced by
    /// `require_active_compressor` before the fixture's water-heating
    /// comparison is accepted.
    #[serde(default)]
    water_heater: Option<WaterHeaterFixturePolicy>,
}

/// The generator's pins on OCHRE. `initial_temp_setpoint_c` is the indoor
/// temperature HARES starts the window from, to which OCHRE's unseeded
/// starting draw is pinned; the harness checks both still hold it.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct OchrePins {
    initial_temp_setpoint_c: Option<f64>,
}

/// The per-fixture `[ev]` section: keys merged into the `"Electric
/// Vehicle"` equipment override. `heater_power_w = 0` is forced for every
/// EV fixture (OCHRE's EV model has no pack thermal state at all: running
/// HARES's preconditioning heater against the reference would be a
/// one-sided divergence blowing the bands by design). `initial_soc`,
/// `battery_temp_c`, and `charging_strategy` pin the deterministic
/// charging scenario on the HARES side; `ochre_event_file` pins the OCHRE
/// side in `tests/python/generate_parity_reference.py` and is declared here
/// so unknown `[ev]` fields still fail closed.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct EvFixturePolicy {
    #[serde(default)]
    initial_soc: Option<f64>,
    #[serde(default)]
    battery_temp_c: Option<f64>,
    #[serde(default)]
    charging_strategy: Option<String>,
    #[serde(default)]
    heater_power_w: Option<f64>,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "consumed by tests/python/generate_parity_reference.py; declared here so unknown [ev] fields fail closed"
    )]
    ochre_event_file: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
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

/// Every complete parity fixture must satisfy its derived metric contract
/// against the committed OCHRE reference within the configured tolerance bands.
#[test]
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
    let mut total_checks = 0usize;
    let mut held_weather = HeldWeatherFiles::new().expect("held-weather temp dir");
    for fixture in &complete {
        match run_and_compare_fixture(fixture, &mut held_weather) {
            Ok(checks) => {
                total_checks += checks.len();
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
    assert!(
        total_checks > 0,
        "parity corpus executed zero checks across {} fixtures",
        complete.len()
    );
    if std::env::var_os("HARES_PARITY_FIXTURE_ROOT").is_none() {
        assert!(
            complete.len() >= 13,
            "the committed parity corpus holds at least 13 complete fixtures; found {}",
            complete.len()
        );
        assert!(
            total_checks >= 70,
            "the committed parity corpus must execute at least 70 derived checks; executed {total_checks}"
        );
    }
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
                end_use: d.end_use.clone(),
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
///   its declared sub-meters: Main + ER + Fan + Pan Heater + Crankcase
///   (the reverse-cycle defrost draw rides the compressor's Main; the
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
    let mut held_weather = HeldWeatherFiles::new().expect("held-weather temp dir");
    for fixture in &complete {
        if let Err(errs) = reconcile_fixture(fixture, &mut held_weather) {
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
    held_weather: &mut HeldWeatherFiles,
    extra: Option<serde_json::Value>,
) -> Result<BTreeMap<String, Vec<Option<f64>>>, String> {
    run_fixture_columns_with_verbosity(fixture, held_weather, extra, None)
}

fn run_fixture_columns_with_verbosity(
    fixture: &ParityFixture,
    held_weather: &mut HeldWeatherFiles,
    extra: Option<serde_json::Value>,
    verbosity: Option<u8>,
) -> Result<BTreeMap<String, Vec<Option<f64>>>, String> {
    let config_contents = fs::read_to_string(&fixture.config_toml).map_err(|err| {
        format!(
            "failed to read fixture config '{}': {err}",
            fixture.config_toml.display()
        )
    })?;
    let config = parse_fixture_config(&config_contents)?;
    let mut sim_config = parse_simulation_config(&config_contents, &config)?;
    if let Some(verbosity) = verbosity {
        for report in &mut sim_config.reports {
            report.selection = Selection::Verbosity(verbosity);
        }
    }
    let weather_path = held_weather
        .path(&fixture.hourly_weather_epw, fixture.time_res_s)
        .map_err(|err| format!("{}: held weather: {err}", fixture.id))?
        .to_path_buf();
    let output_dir =
        tempfile::tempdir().map_err(|err| format!("failed to create output directory: {err}"))?;
    let frame_path = output_dir.path().join(format!("{}.parquet", fixture.id));
    let dwelling_config = fixture_dwelling_config(
        fixture,
        &config,
        sim_config,
        &frame_path,
        &weather_path,
        extra,
    )?;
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

/// The inverted 72 F / 68 F fixture starts at its reconciled midpoint, not
/// above the raw cooling pair's turn-on threshold. Its first step delivers
/// no cooling, and no later step delivers heating and cooling together.
#[test]
fn inverted_setpoint_fixture_avoids_spurious_and_simultaneous_cooling() {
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
    let mut held_weather = HeldWeatherFiles::new().expect("held-weather temp dir");
    let columns = run_fixture_columns_with_verbosity(&fixture, &mut held_weather, None, Some(4))
        .expect("the inverted-setpoint fixture runs with delivered-HVAC telemetry");
    let expected_rows = columns.values().next().map_or(0, Vec::len);
    let heating = require_finite_series(
        &columns,
        "HVAC Heating Delivered (W)",
        expected_rows,
        &fixture.id,
        "delivered_hvac",
        "actual",
    )
    .expect("delivered heating is complete and finite");
    let cooling = require_finite_series(
        &columns,
        "HVAC Cooling Delivered (W)",
        expected_rows,
        &fixture.id,
        "delivered_hvac",
        "actual",
    )
    .expect("delivered cooling is complete and finite");
    assert_eq!(
        cooling[0], 0.0,
        "the midpoint start must not call for cooling on step 0"
    );
    for (step, (heating_w, cooling_w)) in heating.iter().zip(&cooling).enumerate() {
        assert!(
            !(*heating_w > 0.0 && *cooling_w > 0.0),
            "step {step}: heating and cooling must not be delivered together: \
             heating={heating_w} W, cooling={cooling_w} W"
        );
    }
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
    let mut held_weather = HeldWeatherFiles::new().expect("held-weather temp dir");
    let scaled = run_fixture_columns(&fixture, &mut held_weather, None)
        .expect("the declared-multiplier run");
    let unscaled = run_fixture_columns(
        &fixture,
        &mut held_weather,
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

    let mut held_weather = HeldWeatherFiles::new().expect("held-weather temp dir");
    let unconfigured = run_fixture_columns(&fixture, &mut held_weather, None)
        .expect("the unconfigured fixture run");
    let zero_pilot = run_fixture_columns(
        &fixture,
        &mut held_weather,
        Some(serde_json::json!({"Gas Water Heater": {"pilot_power_w": 0.0}})),
    )
    .expect("the explicit zero-pilot run");
    let standing_pilot = run_fixture_columns(
        &fixture,
        &mut held_weather,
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
    let mut held_weather = HeldWeatherFiles::new().expect("held-weather temp dir");
    let actual =
        run_fixture_columns(&fixture, &mut held_weather, None).expect("the current fixture run");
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
    let mut held_weather = HeldWeatherFiles::new().expect("held-weather temp dir");
    let actual =
        run_fixture_columns(&fixture, &mut held_weather, None).expect("the declared fan-power run");
    let pre_fix_default = run_fixture_columns(
        &fixture,
        &mut held_weather,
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
fn reconcile_fixture(
    fixture: &ParityFixture,
    held_weather: &mut HeldWeatherFiles,
) -> Result<(), Vec<String>> {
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

    let weather_path = held_weather
        .path(&fixture.hourly_weather_epw, fixture.time_res_s)
        .map_err(|err| vec![format!("{}: held weather: {err}", fixture.id)])?
        .to_path_buf();
    let defaults_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
    let dwelling_config = DwellingConfig {
        hpxml: InputSource::Path(fixture.building_xml.clone()),
        schedule: Some(InputSource::Path(fixture.schedule_csv.clone())),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(defaults_path),
        settings: DwellingSettings::new(
            sim_config,
            dwelling_overrides(&config, &fixture.building_xml)
                .map_err(|err| vec![format!("{}: {err}", fixture.id)])?,
            config.bldg_id.unwrap_or(1),
            None,
        ),
        zone_manifest: None,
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
    let mut end_use_names: Vec<(EndUse, Vec<&ReconciledInstance>)> = Vec::new();
    for instance in &roster {
        let group = end_use_names
            .iter_mut()
            .find(|(end_use, _)| *end_use == instance.end_use)
            .map(|(_, members)| members);
        match group {
            Some(members) => members.push(instance),
            None => end_use_names.push((instance.end_use.clone(), vec![instance])),
        }
    }
    let mut all_instances: Vec<&ReconciledInstance> = Vec::new();
    let mut all_aggregates: Vec<String> = Vec::new();
    for (end_use, members) in &end_use_names {
        let end_use_label = end_use.display_name();
        let aggregate_name = format!("{end_use_label} End Use Electric Power (kW)");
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
                    &format!("{}: row {row}: {end_use_label} end use", fixture.id),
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
        let (Ok(electric), Ok(main), Ok(er), Ok(fan), Ok(pan), Ok(crankcase)) = (
            meter("Electric Power (kW)"),
            meter("Main Power (kW)"),
            meter("ER Power (kW)"),
            meter("Fan Power (kW)"),
            meter("Pan Heater Power (kW)"),
            meter("Crankcase Power (kW)"),
        ) else {
            failures.push(format!(
                "{}: the heat-pump meter columns for '{prefix}' are incomplete",
                fixture.id
            ));
            continue;
        };
        for row in 0..row_count {
            let parts = [main, er, fan, pan, crankcase].map(|c| c.get(row).copied().flatten());
            let (
                Some(total_e),
                [
                    Some(main_v),
                    Some(er_v),
                    Some(fan_v),
                    Some(pan_v),
                    Some(crankcase_v),
                ],
            ) = (electric.get(row).copied().flatten(), parts)
            else {
                failures.push(format!(
                    "{}: row {row}: null meter cell in '{prefix}'",
                    fixture.id
                ));
                continue;
            };
            sum_close(
                total_e,
                &[main_v, er_v, fan_v, pan_v, crankcase_v],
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
            .filter(|instance| instance.end_use == EndUse::HVAC_HEATING)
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
            .filter(|zone| zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned())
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
    weather_path: &Path,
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
            // The weather the engine reads is the fixture's hourly source
            // (shared Denver unless the case supplies an override), held at
            // its step by the shared Rust helper: the OCHRE comparison's
            // zero-order hold lives in the adapter, not in an engine override,
            // and is generated on demand.
            weather_path.to_path_buf(),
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
        zone_manifest: None,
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
        .any(|zone| zone.kind == hares_types::SpaceKind::Attic))
}

fn run_and_compare_fixture(
    fixture: &ParityFixture,
    held_weather: &mut HeldWeatherFiles,
) -> Result<Vec<MetricCheck>, String> {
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
    let weather_path = held_weather
        .path(&fixture.hourly_weather_epw, fixture.time_res_s)
        .map_err(|err| format!("{}: held weather: {err}", fixture.id))?
        .to_path_buf();

    let output_dir =
        tempfile::tempdir().map_err(|err| format!("failed to create output directory: {err}"))?;
    let csv_path = output_dir.path().join(format!("{}.parquet", fixture.id));
    // The harness reads the run's parquet file: the fixture's report (its
    // verbosity selection) redirected to the harness's own destination.
    let dwelling_config =
        fixture_dwelling_config(fixture, &config, sim_config, &csv_path, &weather_path, None)?;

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
    let active_compressor_policy = config.water_heater.as_ref();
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

    #[test]
    fn fixture_config_rejects_unknown_fields_in_top_level_and_policy_sections() {
        for (label, toml_text) in [
            ("top-level", "bldg_id = 1\nunknown_section = true\n"),
            ("ochre", "[ochre]\ninitial_temp_setpoint = 18.0\n"),
            ("ev", "[ev]\ninital_soc = 0.5\n"),
            ("property_parity", "[property_parity]\nequipment_cnt = 14\n"),
        ] {
            let err = parse_fixture_config(toml_text)
                .expect_err(&format!("{label} unknown field must fail closed"));
            assert!(err.contains("unknown field"), "{label}: {err}");
        }
    }

    #[test]
    fn ev_section_accepts_ochre_event_file_alongside_hares_overrides() {
        let config = parse_fixture_config(
            "[ev]\n\
             initial_soc = 0.5\n\
             ochre_event_file = \"ev_events.csv\"\n",
        )
        .expect("declared [ev] fields including ochre_event_file must parse");
        assert!(config.ev.is_some());
    }
}
