use std::collections::{BTreeMap, BTreeSet};

use hares_types::{EndUse, FuelType};

use super::tolerance::{
    ANNUAL_WATER_HEATER_ENERGY_REL_PCT_MAX, EV_SOC_MAE_ABS_MAX, MetricCheck,
    PEAK_HVAC_POWER_REL_PCT_MAX, SHORT_WINDOW_HVAC_ENERGY_REL_PCT_MAX,
    SHORT_WINDOW_TOTAL_SITE_ENERGY_REL_PCT_MAX, ToleranceBand, ZONE_TEMP_CONDITIONED_C_MAE_MAX,
    ZONE_TEMP_UNCONDITIONED_C_MAE_MAX, check_absolute_mae, check_recorded_absolute_mae,
    check_recorded_divergence, check_relative_percent,
};

const METRIC_ZONE_TEMP_CONDITIONED: &str = "zone_temperature_conditioned_mae_c";
const METRIC_ZONE_TEMP_UNCONDITIONED: &str = "zone_temperature_unconditioned_mae_c";
const METRIC_SHORT_WINDOW_HVAC_ENERGY: &str = "short_window_hvac_energy_relative_percent";
pub(super) const METRIC_ANNUAL_WATER_HEATER_ENERGY: &str =
    "annual_water_heater_energy_relative_percent";
const METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY: &str =
    "short_window_total_site_energy_relative_percent";
const METRIC_PEAK_HVAC_POWER: &str = "peak_hvac_power_relative_percent";
const METRIC_EV_SOC: &str = "ev_soc_mae_absolute";

/// The exact indoor temperature column both frames carry.
pub(super) const INDOOR_TEMPERATURE_COLUMN: &str = "Temperature - Indoor (C)";
/// The exact unconditioned zone column a `verbosity >= 5` attic frame
/// carries on both sides, paired same-column rather than by a name list
/// that could match an Attic against a Foundation.
const ATTIC_TEMPERATURE_COLUMN: &str = "Temperature - Attic (C)";
/// The whole-site electric column both frames carry.
const TOTAL_ELECTRIC_POWER_COLUMN: &str = "Total Electric Power (kW)";
/// The EV state-of-charge columns, HARES' prefixed name against OCHRE's.
const EV_SOC_ACTUAL_COLUMN: &str = "Electric Vehicle SOC (-)";
const EV_SOC_REFERENCE_COLUMN: &str = "EV SOC (-)";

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
const RESSTOCK_WH_RECORDED_ACTUAL_KWH: f64 = 12.484_825_830_666_901;
const RESSTOCK_WH_RECORDED_REFERENCE_KWH: f64 = 4.084_585_877_656_337;

/// The recorded anchors for the `resstock_bldg0112631_24h` HVAC divergence:
/// OCHRE reconciles the fixture's inverted 72 F / 68 F pair with its 1 C gap
/// while OpenStudio-HPXML (and HARES) uses the exact midpoint (D-052), live
/// DOE-2 exterior convection changes the exterior heat balance (D-064), and
/// OCHRE credits duct thermal regain a second time while HARES's dynamic duct
/// model moves the physical conductor and leakage heat through the crawlspace
/// duct zone (D-065); the crawlspace and foundation also couple to the 2D
/// Kiva ground domain, the unified two-sided StarMesh TARP interior
/// convection lowers HARES's heating demand, and the exact-T^4 interior
/// longwave with dynamic ISO 15099 window interior convection (D-070) moves
/// it further. Over the 24 h window HARES delivers 43.435737 kWh against
/// OCHRE's 49.498260 kWh (12.25 % less) and peaks at 0.920610 kW against
/// 0.182514 kW. The lock catches a drift of either side independently rather
/// than pretending they agree.
const RESSTOCK_HVAC_RECORDED_ACTUAL_KWH: f64 = 43.435_736_805_141_396;
const RESSTOCK_HVAC_RECORDED_REFERENCE_KWH: f64 = 49.498_259_690_609_18;
const RESSTOCK_HVAC_RECORDED_ACTUAL_PEAK_KW: f64 = 0.920_609_974_420_933;
const RESSTOCK_HVAC_RECORDED_REFERENCE_PEAK_KW: f64 = 0.182_513_712_155_606_05;

/// One instance's side of the reconciliation, from the dwelling's own
/// roster: the column prefix (the instance name the columns are written
/// under), the typed end use the rollup and metric derivation group by,
/// and the fuel the water-heating resolver partitions on.
pub(super) struct ReconciledInstance {
    pub(super) name: String,
    pub(super) end_use: EndUse,
    pub(super) fuel: FuelType,
    /// The heat-pump-heater column family's gate: the instance declares
    /// the pan heater power, and no other heating equipment does.
    pub(super) is_hp_heater: bool,
}

/// Which frame a series is read from, named in every failure so a missing
/// column points at the side that lacks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ParquetSide {
    Actual,
    Reference,
}

impl ParquetSide {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Actual => "actual",
            Self::Reference => "reference",
        }
    }
}

/// The metric a fixture's roster, verbosity and zone set derive. The set is
/// closed and matched exhaustively everywhere, so a new variant cannot fall
/// through a catch-all arm and vanish from the corpus silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ParityMetric {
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
pub(super) fn required_metrics(
    roster: &[ReconciledInstance],
    verbosity: u8,
    has_attic_zone: bool,
) -> Vec<ParityMetric> {
    let has_hvac = roster.iter().any(|instance| {
        instance.end_use == EndUse::HVAC_HEATING || instance.end_use == EndUse::HVAC_COOLING
    });
    let has_water_heating = roster
        .iter()
        .any(|instance| instance.end_use == EndUse::WATER_HEATING);
    let has_ev = roster.iter().any(|instance| instance.end_use == EndUse::EV);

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
        // models put the same total capacitance in different places, OCHRE
        // uses its fixed ground-temperature schedule while HARES couples the
        // slab to the 2D Kiva soil domain, the unified two-sided StarMesh TARP
        // interior convection lowers the peak heating demand at the cold start,
        // the exact-T^4 interior longwave with dynamic ISO 15099 window
        // interior convection (D-070) moves it further, and the one-hour
        // window ends mid-cycle: HARES delivers 5.289248 kWh against OCHRE's
        // 6.383620 kWh (17.14 % less HVAC energy), and 5.609608 kWh against
        // 6.703980 kWh total site (16.32 % less). The indoor temperatures
        // remain inside the 0.6 C band. The two-sided recorded locks hold
        // each side within 2 % of its measured anchor instead of widening a
        // one-sided band.
        ("cz6b_resistance_res_wh", ParityMetric::ShortWindowHvacEnergy) => {
            Some(ToleranceBand::RecordedDivergence {
                recorded_actual: 5.289_248_369_527_674,
                recorded_reference: 6.383_620_372_011_027,
                max_drift_percent: 2.0,
            })
        }
        ("cz6b_resistance_res_wh", ParityMetric::ShortWindowTotalSiteEnergy) => {
            Some(ToleranceBand::RecordedDivergence {
                recorded_actual: 5.609_608_161_055_773,
                recorded_reference: 6.703_980_163_539_126,
                max_drift_percent: 2.0,
            })
        }
        // cz4a_ashp_hpwh_active: the fixture is the only one whose
        // unconditioned metric runs (verbosity 7), and its attic sits near
        // -14.7 C mean (-15.072 to -14.345 C) over the window. HARES's
        // former fixed 293.15 K interior and inter-zone longwave
        // linearization over-coupled the attic floor's attic-facing star
        // edge relative to OCHRE's full T^4 radiation near 258.4 K; the
        // current exact-T^4 path removes that approximation. Restoring the
        // inter-zone exterior edge moved the attic
        // residual from 0.489 C to 1.037 C, live DOE-2 exterior convection
        // on the attic roof and walls (D-064) moved it to 1.251 C, and the
        // corrected static duct fallback splitting the duct zone with
        // no-regain delivery effectiveness and the fixture's resolved Denver
        // site station (D-065) moved the measured attic residual to
        // 1.541979 C; regenerating the reference with OCHRE HVAC on its ideal
        // load-to-setpoint path re-measured it at 1.619794 C, the Kiva
        // annual-mean baseline with its full seasonal lead-in measured it at
        // 1.654315 C, the unified two-sided StarMesh TARP interior convection
        // on the conditioned ceiling face re-measured it at 1.749376 C, and
        // the exact-T^4 interior longwave with dynamic ISO 15099 window
        // interior convection (D-070) re-measured it at 1.750248 C. A
        // two-sided residual lock holds the intentional divergence within 2
        // percent in either direction instead of widening a one-sided band,
        // and the conditioned zone stays inside its 0.6 C band.
        ("cz4a_ashp_hpwh_active", ParityMetric::ZoneTempUnconditioned { .. }) => {
            Some(ToleranceBand::RecordedAbsoluteMae {
                recorded_mae: 1.750_248_007_202_502,
                max_drift_percent: 2.0,
            })
        }
        // cz5a_minisplit_gas_wh peak HVAC power: the one-hour cold-start
        // window cycles the mini-split heat pump near its design point; the
        // unified two-sided StarMesh TARP interior convection lowers the
        // peak heating demand on the HARES side, and the exact-T^4 interior
        // longwave with dynamic ISO 15099 window interior convection (D-070)
        // moves it further, leaving a measured pair of 11.731578 kW against
        // OCHRE's 14.809399 kW (a 20.78 % raw deviation, just past the
        // default 20 % one-sided band). The two-sided lock keeps both sides
        // within 2 % of their measured anchors and keeps the divergence
        // visible instead of widening the relative band.
        ("cz5a_minisplit_gas_wh", ParityMetric::PeakHvacPower) => {
            Some(ToleranceBand::RecordedDivergence {
                recorded_actual: 11.731_578_109_463_069,
                recorded_reference: 14.809_398_647_054_89,
                max_drift_percent: 2.0,
            })
        }
        // resstock_bldg0112631_24h HVAC energy and peak power: the fixture's
        // inverted 72 F / 68 F pair. OCHRE separates the pair by its fixed
        // 1 C minimum (20.611 / 21.611 C) while OpenStudio-HPXML and HARES
        // reconcile it to the exact midpoint (21.111 / 21.111 C), a genuine
        // reference divergence (D-052), live DOE-2 exterior convection shifts
        // the exterior heat balance (D-064), OCHRE double-counts duct
        // thermal regain while the dynamic duct model moves the physical heat
        // through the crawlspace duct zone (D-065), the crawlspace slab and
        // foundation walls couple to the 2D Kiva ground domain, the unified
        // two-sided StarMesh TARP interior convection lowers the heating
        // demand, and the exact-T^4 interior longwave with dynamic ISO 15099
        // window interior convection (D-070) moves it further. The two-sided
        // locks hold each side within 2 % of its recorded value independently,
        // so a drift of either side fails
        // even as the raw divergence moves.
        ("resstock_bldg0112631_24h", ParityMetric::ShortWindowHvacEnergy) => {
            Some(ToleranceBand::RecordedDivergence {
                recorded_actual: RESSTOCK_HVAC_RECORDED_ACTUAL_KWH,
                recorded_reference: RESSTOCK_HVAC_RECORDED_REFERENCE_KWH,
                max_drift_percent: 2.0,
            })
        }
        ("resstock_bldg0112631_24h", ParityMetric::PeakHvacPower) => {
            Some(ToleranceBand::RecordedDivergence {
                recorded_actual: RESSTOCK_HVAC_RECORDED_ACTUAL_PEAK_KW,
                recorded_reference: RESSTOCK_HVAC_RECORDED_REFERENCE_PEAK_KW,
                max_drift_percent: 2.0,
            })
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
        _ => None,
    }
}

/// Reads one column as a finite series of exactly `expected_rows` values, or
/// returns an error naming the fixture, metric, side, column and row. Never
/// drops a null or a non-finite cell and never accepts a length mismatch, so
/// a schema change cannot shift row identities silently.
pub(super) fn require_finite_series(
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
pub(super) fn integrate_kw_series(series: &[f64], time_res_s: f64) -> Result<f64, String> {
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
        .filter(|instance| instance.end_use == EndUse::WATER_HEATING)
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
            match band {
                ToleranceBand::AbsoluteMae { max_abs } => Ok(check_absolute_mae(
                    METRIC_ZONE_TEMP_UNCONDITIONED,
                    &actual_series,
                    &reference_series,
                    max_abs,
                )),
                ToleranceBand::RecordedAbsoluteMae {
                    recorded_mae,
                    max_drift_percent,
                } => Ok(check_recorded_absolute_mae(
                    METRIC_ZONE_TEMP_UNCONDITIONED,
                    &actual_series,
                    &reference_series,
                    recorded_mae,
                    max_drift_percent,
                )),
                other => Err(format!(
                    "fixture={fixture_id} metric={METRIC_ZONE_TEMP_UNCONDITIONED}: expected an \
                     absolute or recorded MAE band, got {other}"
                )),
            }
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
            match band {
                ToleranceBand::RecordedDivergence {
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                } => Ok(check_recorded_divergence(
                    METRIC_SHORT_WINDOW_HVAC_ENERGY,
                    actual_kwh,
                    reference_kwh,
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                )),
                ToleranceBand::RelativePercent { max_percent } => Ok(check_relative_percent(
                    METRIC_SHORT_WINDOW_HVAC_ENERGY,
                    actual_kwh,
                    reference_kwh,
                    max_percent,
                )),
                ToleranceBand::AbsoluteMae { .. } | ToleranceBand::RecordedAbsoluteMae { .. } => {
                    Err(format!(
                        "fixture={fixture_id} metric={METRIC_SHORT_WINDOW_HVAC_ENERGY}: an absolute \
                     MAE band does not apply to a fuel-total comparison"
                    ))
                }
            }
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
                ToleranceBand::AbsoluteMae { .. } | ToleranceBand::RecordedAbsoluteMae { .. } => {
                    Err(format!(
                        "fixture={fixture_id} metric={METRIC_ANNUAL_WATER_HEATER_ENERGY}: an absolute \
                     MAE band does not apply to a fuel-total comparison"
                    ))
                }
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
            match band {
                ToleranceBand::RecordedDivergence {
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                } => Ok(check_recorded_divergence(
                    METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY,
                    actual_kwh,
                    reference_kwh,
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                )),
                ToleranceBand::RelativePercent { max_percent } => Ok(check_relative_percent(
                    METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY,
                    actual_kwh,
                    reference_kwh,
                    max_percent,
                )),
                ToleranceBand::AbsoluteMae { .. } | ToleranceBand::RecordedAbsoluteMae { .. } => {
                    Err(format!(
                        "fixture={fixture_id} metric={METRIC_SHORT_WINDOW_TOTAL_SITE_ENERGY}: an \
                         absolute MAE band does not apply to an energy-total comparison"
                    ))
                }
            }
        }
        ParityMetric::PeakHvacPower => {
            let actual_peak =
                peak_hvac_power(actual, expected_rows, fixture_id, ParquetSide::Actual)?;
            let reference_peak =
                peak_hvac_power(reference, expected_rows, fixture_id, ParquetSide::Reference)?;
            match band {
                ToleranceBand::RecordedDivergence {
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                } => Ok(check_recorded_divergence(
                    METRIC_PEAK_HVAC_POWER,
                    actual_peak,
                    reference_peak,
                    recorded_actual,
                    recorded_reference,
                    max_drift_percent,
                )),
                ToleranceBand::RelativePercent { max_percent } => Ok(check_relative_percent(
                    METRIC_PEAK_HVAC_POWER,
                    actual_peak,
                    reference_peak,
                    max_percent,
                )),
                ToleranceBand::AbsoluteMae { .. } | ToleranceBand::RecordedAbsoluteMae { .. } => {
                    Err(format!(
                        "fixture={fixture_id} metric={METRIC_PEAK_HVAC_POWER}: an absolute MAE band \
                     does not apply to a power comparison"
                    ))
                }
            }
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
pub(super) fn compare_metrics(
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
pub(super) fn option_frame(
    entries: &[(&str, Vec<Option<f64>>)],
) -> BTreeMap<String, Vec<Option<f64>>> {
    entries
        .iter()
        .map(|(name, series)| ((*name).to_string(), series.clone()))
        .collect()
}

#[cfg(test)]
mod hvac_prefix_matcher_tests {
    use super::{
        HVAC_PREFIXES, KWH_PER_THERM, ParquetSide, hvac_energy_kwh, matches_hvac_prefix,
        option_frame, peak_hvac_power,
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
    use hares_types::{EndUse, FuelType};

    use super::{ParquetSide, ReconciledInstance, option_frame, water_heating_energy_kwh};

    fn wh(name: &str, fuel: FuelType) -> ReconciledInstance {
        ReconciledInstance {
            name: name.to_string(),
            end_use: EndUse::WATER_HEATING,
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
mod parity_metric_contract_tests {
    use hares_types::{EndUse, FuelType};

    use super::*;

    fn instance(name: &str, end_use: EndUse, fuel: FuelType) -> ReconciledInstance {
        ReconciledInstance {
            name: name.to_string(),
            end_use,
            fuel,
            is_hp_heater: false,
        }
    }

    #[test]
    fn required_metrics_derives_the_closed_set() {
        let roster = vec![
            instance("Ideal HVAC", EndUse::HVAC_HEATING, FuelType::Electric),
            instance(
                "Resistance Water Heater",
                EndUse::WATER_HEATING,
                FuelType::Electric,
            ),
            instance("Electric Vehicle", EndUse::EV, FuelType::Electric),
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
        let roster = vec![instance(
            "Ideal HVAC",
            EndUse::HVAC_HEATING,
            FuelType::Electric,
        )];
        let metrics = required_metrics(&roster, 3, false);
        assert!(!metrics.contains(&ParityMetric::EvSoc), "{metrics:?}");
        assert!(metrics.contains(&ParityMetric::ShortWindowHvacEnergy));
    }

    #[test]
    fn required_metrics_include_hvac_for_a_cooling_only_roster() {
        let roster = vec![instance(
            "Air Conditioner",
            EndUse::HVAC_COOLING,
            FuelType::Electric,
        )];
        let metrics = required_metrics(&roster, 3, false);
        assert!(metrics.contains(&ParityMetric::ShortWindowHvacEnergy));
        assert!(metrics.contains(&ParityMetric::PeakHvacPower));
    }

    #[test]
    fn required_metrics_add_attic_temperature_only_at_verbosity_five() {
        let roster = vec![instance(
            "Ideal HVAC",
            EndUse::HVAC_HEATING,
            FuelType::Electric,
        )];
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
        let roster = vec![instance(
            "Ideal HVAC",
            EndUse::HVAC_HEATING,
            FuelType::Electric,
        )];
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
        let roster = vec![instance(
            "Ideal HVAC",
            EndUse::HVAC_HEATING,
            FuelType::Electric,
        )];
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
        let roster = vec![instance("Electric Vehicle", EndUse::EV, FuelType::Electric)];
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
        let roster = vec![instance("Electric Vehicle", EndUse::EV, FuelType::Electric)];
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

    /// The inverted-pair fixture locks its HVAC energy and peak power to
    /// recorded anchors too: the OpenStudio-HPXML midpoint against OCHRE's
    /// 1 C separation is a documented divergence, not a band to widen.
    #[test]
    fn resstock_hvac_uses_two_sided_recorded_divergences() {
        for metric in [
            ParityMetric::ShortWindowHvacEnergy,
            ParityMetric::PeakHvacPower,
        ] {
            let rule = fixture_rule("resstock_bldg0112631_24h", metric);
            assert!(
                matches!(
                    rule,
                    Some(ToleranceBand::RecordedDivergence {
                        max_drift_percent,
                        ..
                    }) if max_drift_percent == 2.0
                ),
                "the resstock {metric:?} rule must be a two-sided recorded divergence: {rule:?}"
            );
        }
    }

    #[test]
    fn minisplit_peak_hvac_power_uses_a_two_sided_recorded_divergence() {
        let rule = fixture_rule("cz5a_minisplit_gas_wh", ParityMetric::PeakHvacPower);
        assert!(
            matches!(
                rule,
                Some(ToleranceBand::RecordedDivergence {
                    max_drift_percent,
                    ..
                }) if max_drift_percent == 2.0
            ),
            "the mini-split peak power rule must be a two-sided recorded divergence: {rule:?}"
        );
    }

    #[test]
    fn active_hpwh_attic_mae_uses_a_two_sided_residual_record() {
        let rule = fixture_rule(
            "cz4a_ashp_hpwh_active",
            ParityMetric::ZoneTempUnconditioned {
                column: ATTIC_TEMPERATURE_COLUMN,
            },
        );
        assert!(
            matches!(
                rule,
                Some(ToleranceBand::RecordedAbsoluteMae {
                    recorded_mae,
                    max_drift_percent: 2.0,
                }) if (recorded_mae - 1.750_248_007_202_502).abs() < 1e-12
            ),
            "the active fixture's attic MAE must be locked in both directions: {rule:?}"
        );
    }

    #[test]
    fn active_hpwh_uses_global_water_heater_band() {
        assert_eq!(
            default_band(ParityMetric::WaterHeaterEnergy),
            ToleranceBand::RelativePercent { max_percent: 0.5 },
            "the global water-heater band stays at 0.5 %"
        );
        let rule = fixture_rule("cz4a_ashp_hpwh_active", ParityMetric::WaterHeaterEnergy);
        assert_eq!(
            rule, None,
            "the active HPWH fixture must pass under the global 0.5 % band once the inlet \
             wet-bulb domain matches OpenStudio-HPXML/EnergyPlus, never a per-fixture override"
        );
    }
}
