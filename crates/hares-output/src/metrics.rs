//! Derived run metrics, computed only when the run requests them.
//!
//! One path: a fixed [`MetricsInputPlan`] (the columns the metrics read,
//! resolved once against the run's producer surface, which the catalogue
//! derives) is built at freeze, and the [`MetricsCalculator`] accumulator
//! is fed per step from the row plan's producer slots. The state is exact
//! at every step, and a run that does not request metrics builds no plan
//! and no accumulator and pays nothing.
//!
//! The one accumulator has two feeds: the run feeds it per step from the
//! row plan's producer slots, and [`metrics_from_table`] feeds it from
//! any Timestep results table, its columns resolved through the
//! catalogue. The two feeds run the same aggregations and produce the
//! same values: a table the run itself recorded scores the run's metrics
//! on bits when given the run's setpoint deadband and COP guard
//! thresholds.
//!
//! The table feed's exact-delta gate checks consecutive `Time` pairs
//! only, so a table truncated at either end passes it: there is no
//! start anchor. The caller owns the table's extent; the coverage year
//! reads the first `Time` value.
//!
//! # Multi-zone table scoring contract
//!
//! `Total Electric Power (kW)` is always required. A multi-zone table must
//! also carry every modelled zone's `Temperature - {label} (C)` column
//! (emitted from report verbosity 2) and, for each conditioned zone with a
//! declared setpoint axis, at least one scheduled or runtime setpoint column
//! for that axis (the per-zone setpoint columns are emitted from verbosity
//! 7). A missing required column fails closed with
//! [`MetricsError::MissingRequiredColumn`] naming the zone, label, and
//! minimum verbosity. A verbosity-7 report carries every legacy required
//! column and scores bit-identically to the in-run metrics. Multi-head zones
//! also require an explicit named selection of their three per-zone
//! multi-head columns, whose verbosity-9 tier is outside every report preset.
//! A verbosity-2 report lacks setpoints and is refused.

use std::collections::BTreeMap;

use arrow::array::{Array, Float64Array, RecordBatch, TimestampMillisecondArray};
use arrow::datatypes::DataType;
use chrono::{DateTime, Datelike, Duration};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use hares_physics::constants::{
    BTU_PER_HR_PER_W, COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C, HOURS_PER_YEAR,
};
use hares_types::Unit;
use hares_types::si_units::energy::therm as therm_marker;
use hares_types::{EndUse, ZoneId};
use uom::si::energy::{joule as joule_marker, kilowatt_hour as kilowatt_hour_marker};
use uom::si::f64::Energy;

use crate::catalogue::{Catalogue, time_field, variable_field};
use crate::columns::{
    ELECTRIC_POWER_SUFFIX, RUNTIME_COOLING_SETPOINT_COL, RUNTIME_HEATING_SETPOINT_COL,
    SCHEDULED_COOLING_SETPOINT_COL, SCHEDULED_HEATING_SETPOINT_COL,
};
use crate::report::{mark_validity_bit, validity_word_count};
use crate::setpoint_band::{DEFAULT_SETPOINT_DEADBAND_C, evaluate_setpoint_band};
use hares_input::{
    DEFAULT_METRICS_MIN_HVAC_DELIVERED_J, DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
    SimulationConfig,
};

const TOTAL_ELECTRIC_POWER_KW: &str = "Total Electric Power (kW)";
const TOTAL_GAS_POWER_THERMS: &str = "Total Gas Power (therms/hour)";
const GRID_ELECTRIC_POWER_KW: &str = "Grid Electric Power (kW)";
const INDOOR_TEMPERATURE_C: &str = "Temperature - Indoor (C)";

/// The reduced tables' step-count column: a period row's step count. The
/// catalogue declares no such variable, so the Timestep table check names
/// this column when it finds one.
const STEP_COUNT_COLUMN: &str = "Step Count";

const EPSILON: f64 = 1e-9;

/// Errors returned by [`MetricsInputPlan::build`],
/// [`MetricsCalculator::new`] and [`metrics_from_table`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MetricsError {
    #[error("metrics snapshot mismatch: {0}")]
    Snapshot(String),
    #[error("time_res_secs must be greater than zero")]
    InvalidTimeResolution,
    #[error("required metrics column missing: {0}")]
    MissingRequiredColumn(String),
    #[error("metrics accumulator `{0}` is non-finite")]
    NonFiniteAccumulator(String),
    #[error(
        "table column `{column}` is {found}, contradicting the catalogue's {expected} declaration"
    )]
    ColumnTypeMismatch {
        column: String,
        expected: String,
        found: String,
    },
    #[error("not a Timestep table: {0}")]
    NonTimestepTable(String),
    #[error("the table is empty: the metrics are computed from a Timestep results table's rows")]
    EmptyTable,
    #[error("setpoint_deadband_c must be finite and non-negative, got {0}")]
    InvalidSetpointDeadband(String),
    #[error("invalid HVAC COP guard configuration: {0}")]
    InvalidCopGuards(String),
    #[error(
        "table batches do not share one schema: batch {batch} differs from the first at column `{column}`"
    )]
    InconsistentBatches { batch: usize, column: String },
    #[error("the evolved metrics input plan is incompatible with the live accumulators: {0}")]
    IncompatiblePlan(String),
    #[error("multi-zone metrics eligible area is invalid: {0}")]
    InvalidEligibleArea(String),
}

/// Total accumulated electric energy over the simulation period.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TotalEnergyKwh {
    /// Net electric energy at the meter — gross consumption minus gross PV
    /// generation (kWh). Positive = import, negative = export. The identity
    /// `net == gross_consumption − gross_pv` holds whenever PV is the only
    /// export source; battery discharge to the grid breaks it by design
    /// (the discharged energy is neither load nor PV).
    pub net_energy_kwh: f64,
    /// Gross electric consumption — the load behind the meter: the net
    /// total plus self-consumed PV generation, which never appears in the
    /// net column (kWh). Non-negative per row; a row where a non-PV source
    /// exports harder than the load contributes zero.
    pub gross_consumption_kwh: f64,
    /// Gross PV generation — abs of negative PV power values (kWh).
    pub gross_pv_generation_kwh: f64,
    /// Energy by end-use key (kWh).
    pub per_end_use: BTreeMap<String, f64>,
    /// Actual simulation duration in hours.
    pub duration_hours: f64,
}

/// Rolling-window peak demand metrics at standard demand intervals.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RollingPeakKw {
    /// Peak 15-minute average demand (kW), converted once from the W
    /// ring the calculator holds.
    pub peak_15min_kw: f64,
    /// Peak 30-minute average demand (kW).
    pub peak_30min_kw: f64,
    /// Peak 60-minute average demand (kW).
    pub peak_60min_kw: f64,
}

/// Peak power metrics.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PeakPowerKw {
    /// Peak instantaneous power by end-use key (kW), converted once from
    /// the W accumulator the calculator holds.
    pub per_end_use: BTreeMap<String, f64>,
    /// Rolling-window peak demand metrics for grid/total power.
    pub rolling: RollingPeakKw,
}

/// Grid interaction demand metrics.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GridInteractionMetrics {
    /// Maximum grid import (positive draw) over the run (kW, converted
    /// once from the W accumulator).
    pub peak_import_kw: f64,
    /// Maximum grid export (positive feed-in) over the run (kW).
    pub peak_export_kw: f64,
}

/// Gas energy metrics, available when a gas power column is present.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GasEnergyMetrics {
    /// Total annual gas energy in therms.
    pub total_therms: f64,
    /// Gas energy converted to kWh via the NIST-exact conversion:
    /// 1 therm = 100,000 BTU(IT) ≈ 29.3071 kWh
    /// (see `hares_physics::units::energy_therms_to_kwh`).
    pub total_kwh_equivalent: f64,
}

/// Envelope component loads (kWh) over the simulation period.
///
/// These represent the net thermal loads imposed on the conditioned zone by
/// each envelope component: positive = heat gain to zone, negative = heat
/// loss. Together with the direct-injection fields (infiltration,
/// ventilation, HVAC, and internal gains) they form the zone's net-load budget.
/// The active-operator heat-balance residual is reported separately as the
/// "Zone Air Heat Balance Residual (W)" column rather than folded into these
/// fields. [`Self::interior_lwr_kwh`] is a gross exchange
/// metric, and [`Self::duct_loss_kwh`] reports deposition into modeled
/// unconditioned duct zones; neither belongs in the conditioned-zone balance.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EnvelopeComponentLoadsKwh {
    /// Window transmitted (through-glass) solar gain only.
    pub window_solar_kwh: f64,
    /// Window conduction into the zone (interior-surface convection —
    /// OCHRE's "Window" component-load category, which covers conduction
    /// plus radiation from the window surface; the solar component is
    /// `window_solar_kwh`).
    pub window_conduction_kwh: f64,
    /// Net conduction from the opaque envelope (wall + floor + roof interior
    /// surfaces) into the conditioned zone. This is the time-lagged fraction
    /// of exterior solar, longwave, and ΔT conduction that actually reaches
    /// zone air — not the gross exterior absorption, which is a boundary
    /// condition on the exterior RC nodes and is reported separately in
    /// observer diagnostics (`EnvelopeComponentGains::opaque_solar_lwr_w`).
    pub opaque_conduction_kwh: f64,
    /// Interior longwave radiation exchange activity (Σ|q_i|/2, see
    /// `EnvelopeComponentGains::interior_lwr_w`). This is a gross exchange
    /// metric, not a net energy gain; summing it into a net-sensible balance
    /// would double-count energy.
    pub interior_lwr_kwh: f64,
    /// Infiltration sensible load.
    pub infiltration_kwh: f64,
    /// Ventilation sensible load.
    pub ventilation_kwh: f64,
    /// HVAC heating delivered to zone.
    pub hvac_heating_kwh: f64,
    /// HVAC cooling delivered to zone.
    pub hvac_cooling_kwh: f64,
    /// Internal gains (occupants, equipment, lighting).
    pub internal_gains_kwh: f64,
    /// Signed duct loss deposited into modeled unconditioned duct zones in
    /// the active delivery direction (positive heating, negative cooling),
    /// zero when duct-zone exchange assists the active delivery direction
    /// (duct heat gain to the airstream in heating, or duct heat removal from
    /// the airstream in cooling). This is not a direct injection into the
    /// conditioned zone.
    pub duct_loss_kwh: f64,
    /// Net convection from internal-mass surfaces to zone air — OCHRE's
    /// "Internal Mass" component-load category. A zone air balance term
    /// (heat redistributed between zone air and thermal mass), not an
    /// exterior envelope load.
    pub internal_mass_kwh: f64,
}

/// Per-zone envelope component loads (kWh) over the simulation period.
///
/// Mirrors [`EnvelopeComponentLoadsKwh`] for one zone and adds the two
/// inter-zone transfer columns the per-zone surface emits. Per-zone duct
/// loss is not emitted as a per-zone column (building-level duct loss lives
/// on [`EnvelopeComponentLoadsKwh::duct_loss_kwh`]), so this struct carries no
/// `duct_loss_kwh` field rather than presenting unavailable duct loss as a
/// measured `0.0 kWh`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ZoneEnvelopeLoadsKwh {
    /// Window transmitted (through-glass) solar gain only.
    pub window_solar_kwh: f64,
    /// Window conduction into the zone.
    pub window_conduction_kwh: f64,
    /// Net conduction from the opaque envelope (wall + floor + roof).
    pub opaque_conduction_kwh: f64,
    /// Interior longwave radiation exchange activity (gross metric).
    pub interior_lwr_kwh: f64,
    /// Infiltration sensible load.
    pub infiltration_kwh: f64,
    /// Ventilation sensible load (forced plus natural).
    pub ventilation_kwh: f64,
    /// HVAC heating delivered to the zone.
    pub hvac_heating_kwh: f64,
    /// HVAC cooling delivered to the zone.
    pub hvac_cooling_kwh: f64,
    /// Internal gains (occupants, equipment, lighting).
    pub internal_gains_kwh: f64,
    /// Net convection from internal-mass surfaces to zone air.
    pub internal_mass_kwh: f64,
    /// Inter-zone partition heat transfer integrated from the zone's
    /// `Interzone Partition Heat Gain` column.
    pub interzone_partition_kwh: f64,
    /// Inter-zone doorway sensible transfer integrated from the zone's
    /// `Interzone Sensible Heat Gain` column.
    pub interzone_sensible_kwh: f64,
}

/// Seasonal HVAC COP guard thresholds: the low-load and minimum-runtime
/// gates a seasonal COP must clear before it is reported. A run whose HVAC
/// operated for fewer than [`Self::min_runtime_fraction`] of its steps, or
/// delivered less than [`Self::min_delivered_j`] joules on a side, reports
/// `None` for that side's COP rather than a standby-dominated value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HvacCopGuards {
    /// Minimum active-step fraction of the run's rows for a seasonal COP.
    pub min_runtime_fraction: f64,
    /// Minimum delivered thermal energy in joules for a seasonal COP.
    pub min_delivered_j: f64,
}

impl Default for HvacCopGuards {
    fn default() -> Self {
        Self {
            min_runtime_fraction: DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            min_delivered_j: DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        }
    }
}

impl HvacCopGuards {
    /// Validates both thresholds fail-closed: the runtime fraction must be
    /// finite and in `[0.0, 1.0]`, the delivered energy finite and
    /// non-negative. A guard the calculator cannot trust is a typed
    /// refusal, never a silently disabled gate.
    ///
    /// # Errors
    ///
    /// [`MetricsError::InvalidCopGuards`] naming the offending threshold
    /// and its bound.
    pub fn validate(&self) -> Result<(), MetricsError> {
        if !self.min_runtime_fraction.is_finite()
            || !(0.0..=1.0).contains(&self.min_runtime_fraction)
        {
            return Err(MetricsError::InvalidCopGuards(format!(
                "min_runtime_fraction must be finite and in [0.0, 1.0], got {}",
                self.min_runtime_fraction
            )));
        }
        if !self.min_delivered_j.is_finite() || self.min_delivered_j < 0.0 {
            return Err(MetricsError::InvalidCopGuards(format!(
                "min_delivered_j must be finite and >= 0.0, got {}",
                self.min_delivered_j
            )));
        }
        Ok(())
    }
}

/// Per-equipment efficiency metrics.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct EfficiencyMetrics {
    /// HVAC heating COP: total thermal output / total electrical input.
    /// `None` if no heating occurred, or if the low-load or minimum-runtime
    /// guard suppressed a standby-dominated season.
    pub hvac_heating_cop: Option<f64>,
    /// HVAC cooling COP: total cooling delivered / total electrical input.
    /// `None` if no cooling occurred, or if the low-load or minimum-runtime
    /// guard suppressed a standby-dominated season.
    pub hvac_cooling_cop: Option<f64>,
    /// HVAC cooling seasonal EER (BTU/Wh): the cooling COP scaled by
    /// [`BTU_PER_HR_PER_W`]. `None` whenever `hvac_cooling_cop` is `None`.
    pub hvac_cooling_seasonal_eer: Option<f64>,
    /// HVAC heating runtime fraction: active heating steps / the run's rows.
    /// `None` when the surface carries no heating plant electric or delivered
    /// column, or the run has no rows.
    pub hvac_heating_runtime_fraction: Option<f64>,
    /// HVAC cooling runtime fraction: active cooling steps / the run's rows.
    /// `None` when the surface carries no cooling plant electric or delivered
    /// column, or the run has no rows.
    pub hvac_cooling_runtime_fraction: Option<f64>,
    /// Water heater COP: total delivered energy / total input energy.
    /// `None` if no water heating occurred.
    pub water_heater_cop: Option<f64>,
    /// Battery round-trip efficiency: energy_out / energy_in.
    /// `None` if no battery cycling occurred.
    pub battery_round_trip_efficiency: Option<f64>,
}

/// Whether the simulation period covers a full calendar year.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SimulationCoverage {
    /// Full non-leap calendar year (8760 h).
    FullYear,
    /// Full leap calendar year (8784 h); energy totals are normalized to 8760 h.
    LeapYear,
    /// Fewer than 8760 hours; totals represent a partial year.
    PartialYear,
    /// More than 8784 hours; totals aggregate multiple years.
    MultiYear,
}

/// Whether the simulation metrics are fully reliable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Reliability {
    /// All power timesteps were present and finite; no accumulators were
    /// poisoned or skipped.
    Reliable,
    /// One or more power timesteps contained missing (null) or non-finite
    /// values that were skipped; downstream consumers should check
    /// `nan_step_count` before trusting aggregate totals.
    Degraded,
}

impl Reliability {
    /// Returns `true` if the reliability status is `Reliable`.
    #[must_use]
    pub fn is_reliable(&self) -> bool {
        matches!(self, Reliability::Reliable)
    }
}

/// Per-zone simulation metrics on a multi-zone model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneMetrics {
    /// Canonical zone key.
    pub zone_key: String,
    /// Human-readable zone label used in output columns.
    pub display_name: String,
    /// Declared zone floor area [m^2], populated across conditioned and
    /// unconditioned zones.
    pub floor_area_m2: f64,
    /// Whether the zone is declared conditioned, distinct from
    /// `served_by_hvac`.
    pub is_conditioned: bool,
    /// Whether a space-conditioning unit serves this zone.
    pub served_by_hvac: bool,
    /// Mean zone air temperature in degrees Celsius over the run. `None`
    /// when no finite temperature sample was recorded for the zone.
    pub mean_temp_c: Option<f64>,
    /// Minimum zone air temperature in degrees Celsius over the run. `None`
    /// when no finite temperature sample was recorded for the zone.
    pub min_temp_c: Option<f64>,
    /// Maximum zone air temperature in degrees Celsius over the run. `None`
    /// when no finite temperature sample was recorded for the zone.
    pub max_temp_c: Option<f64>,
    /// Hours inside the zone's setpoint band. `None` for floating
    /// unconditioned zones and zones without finite setpoint data.
    pub comfort_hours: Option<f64>,
    /// Hours outside the zone's setpoint band.
    pub unmet_load_hours: Option<f64>,
    /// Hours below the zone's heating bound.
    pub unmet_heating_hours: Option<f64>,
    /// Hours above the zone's cooling bound.
    pub unmet_cooling_hours: Option<f64>,
    /// Per-zone envelope component loads, when the per-zone columns exist.
    pub envelope_loads_kwh: Option<ZoneEnvelopeLoadsKwh>,
    /// Multi-head HVAC metered electric energy attributed to the zone `[kWh]`,
    /// including the head's standby share. Populated only for zones served by
    /// a dual-mode multi-head system; every other zone serializes no field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hvac_electric_kwh: Option<f64>,
    /// Multi-head HVAC delivered heating energy `[kWh]`, from the existing
    /// per-zone delivered accumulator. Populated only for multi-head zones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hvac_heating_delivered_kwh: Option<f64>,
    /// Multi-head HVAC delivered cooling energy `[kWh]`, from the existing
    /// per-zone delivered accumulator. Populated only for multi-head zones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hvac_cooling_delivered_kwh: Option<f64>,
    /// Multi-head HVAC unmet sensible heating demand `[kWh]`. Populated only for
    /// multi-head zones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmet_heating_kwh: Option<f64>,
    /// Multi-head HVAC unmet sensible cooling demand `[kWh]`. Populated only for
    /// multi-head zones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmet_cooling_kwh: Option<f64>,
}

/// Input metadata for one multi-zone metrics entry, supplied by the dwelling
/// at roster freeze.
#[derive(Debug, Clone, PartialEq)]
pub struct ZoneMetricSpec {
    pub zone_key: String,
    pub display_name: String,
    pub zone_id: ZoneId,
    pub floor_area_m2: f64,
    pub is_conditioned: bool,
    pub served_by_hvac: bool,
    /// Whether this zone has a declared or equipment-supplied heating setpoint.
    pub has_heating_setpoint: bool,
    /// Whether this zone has a declared or equipment-supplied cooling setpoint.
    pub has_cooling_setpoint: bool,
    /// Whether a dual-mode multi-head HVAC unit serves this zone, gating the
    /// five optional multi-head `ZoneMetrics` fields.
    pub multi_head: bool,
}

/// Resolved per-zone envelope input slots for a multi-zone metrics plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ZoneEnvelopeSlots {
    pub window_solar: Option<usize>,
    pub wall: Option<usize>,
    pub floor: Option<usize>,
    pub roof: Option<usize>,
    pub window: Option<usize>,
    pub internal_mass: Option<usize>,
    pub infiltration: Option<usize>,
    pub forced_ventilation: Option<usize>,
    pub natural_ventilation: Option<usize>,
    pub interior_lwr: Option<usize>,
    pub internal_gains: Option<usize>,
    pub hvac_heating: Option<usize>,
    pub hvac_cooling: Option<usize>,
    /// Per-zone `Interzone Partition Heat Gain` column.
    #[serde(default)]
    pub interzone_partition: Option<usize>,
    /// Per-zone `Interzone Sensible Heat Gain` column.
    #[serde(default)]
    pub interzone_sensible: Option<usize>,
}

/// Resolved per-zone metrics inputs, frozen at roster freeze.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneMetricInputs {
    pub zone_key: String,
    pub display_name: String,
    pub zone_id: ZoneId,
    pub floor_area_m2: f64,
    pub is_conditioned: bool,
    pub served_by_hvac: bool,
    #[serde(default)]
    pub multi_head: bool,
    pub deadband_c: f64,
    pub temperature_slot: usize,
    pub heating: AxisSetpointSnapshot,
    pub cooling: AxisSetpointSnapshot,
    pub envelope: ZoneEnvelopeSlots,
    /// Per-zone `Multi-Head HVAC Electric Power` column slot, required for a
    /// multi-head zone and absent otherwise.
    #[serde(default)]
    pub multi_head_hvac_electric: Option<usize>,
    /// Per-zone `Multi-Head Unmet Heating` column slot, required for a
    /// multi-head zone and absent otherwise.
    #[serde(default)]
    pub multi_head_unmet_heating: Option<usize>,
    /// Per-zone `Multi-Head Unmet Cooling` column slot, required for a
    /// multi-head zone and absent otherwise.
    #[serde(default)]
    pub multi_head_unmet_cooling: Option<usize>,
}

/// Per-zone metrics accumulator state, one entry per resolved zone input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ZoneMetricAccumulatorSnapshot {
    /// Canonical zone key this accumulator belongs to.
    #[serde(default)]
    pub zone_key: String,
    pub sum_temp_c: f64,
    pub min_temp_c: Option<f64>,
    pub max_temp_c: Option<f64>,
    pub temp_count: u64,
    pub comfort_step_count: f64,
    pub unmet_step_count: f64,
    pub unmet_heating_step_count: f64,
    pub unmet_cooling_step_count: f64,
    pub saw_setpoint_value: bool,
    pub envelope_window_solar_j: f64,
    pub envelope_wall_j: f64,
    pub envelope_floor_j: f64,
    pub envelope_roof_j: f64,
    pub envelope_window_j: f64,
    pub envelope_internal_mass_j: f64,
    pub envelope_infiltration_j: f64,
    pub envelope_ventilation_j: f64,
    pub envelope_interior_lwr_j: f64,
    pub envelope_internal_gains_j: f64,
    pub envelope_hvac_heating_j: f64,
    pub envelope_hvac_cooling_j: f64,
    #[serde(default)]
    pub envelope_interzone_partition_j: f64,
    #[serde(default)]
    pub envelope_interzone_sensible_j: f64,
    /// Multi-head HVAC metered electric energy attributed to the zone `[J]`.
    #[serde(default)]
    pub hvac_electric_j: f64,
    /// Multi-head HVAC unmet sensible heating demand `[J]`.
    #[serde(default)]
    pub unmet_heating_j: f64,
    /// Multi-head HVAC unmet sensible cooling demand `[J]`.
    #[serde(default)]
    pub unmet_cooling_j: f64,
}

/// Final simulation metrics.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SimulationMetrics {
    pub total_energy_kwh: TotalEnergyKwh,
    pub peak_power_kw: PeakPowerKw,
    /// Hours inside the active setpoint band, as a conditioned-floor-area
    /// weighted mean across the eligible population: conditioned zones whose
    /// setpoint columns carry at least one finite value. `None` when no zone
    /// is eligible (a free-floating home with no HVAC never writes one), and
    /// `Some(0.0)` when every setpoint axis is disabled.
    pub comfort_hours: Option<f64>,
    /// Hours the indoor temperature sat outside an active setpoint band,
    /// using the same conditioned-floor-area weighted mean and eligible
    /// population as [`Self::comfort_hours`]; the band evaluation carries no
    /// capacity, power, or delivery gate.
    pub unmet_load_hours: Option<f64>,
    /// Fraction of the gross load (consumption behind the meter) covered by
    /// PV generation. Can exceed 1.0 when generation exceeds load (net-positive
    /// home); 0.0 when no consumption was recorded. `None` without a PV column.
    pub renewable_energy_fraction: Option<f64>,
    pub grid_interaction_metrics: GridInteractionMetrics,
    /// Envelope component loads. `None` if component gain columns not present.
    pub envelope_loads_kwh: Option<EnvelopeComponentLoadsKwh>,
    /// Per-equipment efficiency metrics. Always present (fields are Option).
    pub efficiency: EfficiencyMetrics,
    /// Fraction of rows that carried a valid but non-finite (NaN or
    /// infinite) setpoint value, so one axis could not be resolved and was
    /// scored on the remaining axes only. A row counts once when any scored
    /// setpoint surface carried partial telemetry: on a single-zone run the
    /// building-level chain when present, and on a multi-zone run only
    /// conditioned zones with declared per-zone setpoint columns (the legacy
    /// building-level chain is ignored). `None` when no scored setpoint
    /// surface is configured.
    pub rows_with_partial_setpoint_data_fraction: Option<f64>,
    /// Actual simulation duration in hours as computed from accumulated rows.
    pub simulation_duration_hours: f64,
    /// Whether the simulation period is a full calendar year.
    pub coverage: SimulationCoverage,
    /// Number of power-value timesteps skipped due to missing (null) or
    /// non-finite (NaN/Inf) values.
    pub nan_step_count: u64,
    /// Reliability status: `Degraded` if any power timesteps were skipped.
    pub metrics_reliability: Reliability,
    /// Per-zone metrics keyed by canonical zone key. Empty for single-zone
    /// models and serialized only when populated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub zone_metrics: BTreeMap<String, ZoneMetrics>,
    /// Worst eligible conditioned zone's unmet-load hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_zone_unmet_load_hours: Option<f64>,
}

/// Extended metrics returned by [`MetricsCalculator::finish`], including gas tracking.
///
/// Derefs to [`SimulationMetrics`] for backward-compatible field access.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FullSimulationMetrics {
    /// Core simulation metrics.
    pub metrics: SimulationMetrics,
    /// Gas energy metrics. `None` when no gas power column was present.
    pub gas_energy: Option<GasEnergyMetrics>,
}

impl std::ops::Deref for FullSimulationMetrics {
    type Target = SimulationMetrics;
    fn deref(&self) -> &SimulationMetrics {
        &self.metrics
    }
}

impl FullSimulationMetrics {
    /// Gas energy metrics. `None` when no gas power column was present.
    #[must_use]
    pub fn gas_energy(&self) -> Option<&GasEnergyMetrics> {
        self.gas_energy.as_ref()
    }

    /// Combined total energy: electric kWh + gas kWh equivalent.
    #[must_use]
    pub fn combined_total_energy_kwh(&self) -> f64 {
        self.metrics.total_energy_kwh.net_energy_kwh
            + self
                .gas_energy
                .as_ref()
                .map_or(0.0, |g| g.total_kwh_equivalent)
    }
}

/// Ring buffer for rolling-window peak demand calculation.
///
/// Stores recent power readings and tracks windowed averages for
/// 15-minute, 30-minute, and 60-minute demand windows.
#[derive(Debug, Clone)]
struct RollingPeakBuffer {
    /// Circular buffer of recent total grid power readings [W].
    buffer: Vec<f64>,
    /// Write head position.
    head: usize,
    /// Number of valid entries currently in the buffer.
    count: usize,
    /// Number of steps that fit in a 15-minute window.
    window_15min: usize,
    /// Number of steps that fit in a 30-minute window.
    window_30min: usize,
    /// Number of steps that fit in a 60-minute window.
    window_60min: usize,
    /// Tracked peak averages.
    peak_15min_w: f64,
    peak_30min_w: f64,
    peak_60min_w: f64,
}

impl RollingPeakBuffer {
    fn new(timestep_h: f64) -> Self {
        // Capacity must hold at least 60 minutes of readings.
        let steps_per_hour = (1.0 / timestep_h).ceil() as usize;
        let capacity = steps_per_hour.max(1);
        let window_15min = ((0.25 / timestep_h).ceil() as usize).max(1);
        let window_30min = ((0.5 / timestep_h).ceil() as usize).max(1);
        let window_60min = capacity;
        Self {
            buffer: vec![0.0; capacity],
            head: 0,
            count: 0,
            window_15min,
            window_30min,
            window_60min,
            peak_15min_w: 0.0,
            peak_30min_w: 0.0,
            peak_60min_w: 0.0,
        }
    }

    fn push(&mut self, value: f64) {
        self.buffer[self.head] = value;
        self.head = (self.head + 1) % self.buffer.len();
        self.count = (self.count + 1).min(self.buffer.len());

        // One reverse walk from the last written position fills all three
        // window sums: each sum sees its window's readings in the same
        // most-recent-first order the three separate walks did, so the
        // averages are bitwise what they were. The window lengths are
        // monotonic (15 <= 30 <= 60 min), so the longest walk's prefix
        // carries the shorter two.
        let cap = self.buffer.len();
        let n15 = self.window_15min.min(self.count);
        let n30 = self.window_30min.min(self.count);
        let n60 = self.window_60min.min(self.count);
        let (mut sum15, mut sum30, mut sum60) = (0.0, 0.0, 0.0);
        for i in 0..n60 {
            let reading = self.buffer[(self.head + cap - 1 - i) % cap];
            if i < n15 {
                sum15 += reading;
            }
            if i < n30 {
                sum30 += reading;
            }
            sum60 += reading;
        }

        // A window with no readings yet leaves its peak at zero, as the
        // per-window average of nothing did.
        if n15 > 0 {
            let avg15 = sum15 / n15 as f64;
            if avg15 > self.peak_15min_w {
                self.peak_15min_w = avg15;
            }
        }
        if n30 > 0 {
            let avg30 = sum30 / n30 as f64;
            if avg30 > self.peak_30min_w {
                self.peak_30min_w = avg30;
            }
        }
        if n60 > 0 {
            let avg60 = sum60 / n60 as f64;
            if avg60 > self.peak_60min_w {
                self.peak_60min_w = avg60;
            }
        }
    }

    fn finish(&self) -> RollingPeakKw {
        // The record keeps its kW reporting names, each converted once
        // from the W ring.
        RollingPeakKw {
            peak_15min_kw: Unit::Kilowatt.from_si(self.peak_15min_w.max(0.0)),
            peak_30min_kw: Unit::Kilowatt.from_si(self.peak_30min_w.max(0.0)),
            peak_60min_kw: Unit::Kilowatt.from_si(self.peak_60min_w.max(0.0)),
        }
    }

    /// The buffer's full mutable state: the ring's contents and position,
    /// the counts and the running peaks.
    fn snapshot(&self) -> MetricsRollingPeakSnapshot {
        MetricsRollingPeakSnapshot {
            buffer: self.buffer.clone(),
            head: self.head,
            count: self.count,
            peak_15min_w: self.peak_15min_w,
            peak_30min_w: self.peak_30min_w,
            peak_60min_w: self.peak_60min_w,
        }
    }

    /// Restores the buffer's mutable state from its snapshot. The window
    /// sizes are the receiver's own (derived from the time resolution).
    /// `MetricsCalculator::validate_snapshot` has already pinned the
    /// snapshot's resolution, ring length, head and count to the receiver.
    /// The length check here remains the restore's own backstop in both
    /// debug and release, so `copy_from_slice` cannot panic on mismatched
    /// rings.
    ///
    /// # Errors
    ///
    /// [`MetricsError::Snapshot`] naming both lengths when the snapshot's
    /// ring does not fit this buffer's resolution.
    fn restore(&mut self, snapshot: MetricsRollingPeakSnapshot) -> Result<(), MetricsError> {
        if snapshot.buffer.len() != self.buffer.len() {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's rolling peak ring holds {} readings, \
                 this run's time resolution needs {}",
                snapshot.buffer.len(),
                self.buffer.len()
            )));
        }
        self.buffer.copy_from_slice(&snapshot.buffer);
        self.head = snapshot.head % self.buffer.len().max(1);
        self.count = snapshot.count.min(self.buffer.len());
        self.peak_15min_w = snapshot.peak_15min_w;
        self.peak_30min_w = snapshot.peak_30min_w;
        self.peak_60min_w = snapshot.peak_60min_w;
        Ok(())
    }
}

/// The metrics' fixed input plan: every column the metrics read, resolved
/// once against the run's producer surface in producer-slot order. The
/// run feed's surface is the row plan's full declared surface, every
/// catalogue variable the producers can produce, whatever the reports
/// select, so every metric computes identically at every verbosity and
/// with no report at all. The table feed resolves against the table's own
/// value columns instead. An input the surface carries no column for
/// stays unresolvable (`None`): the metric that reads it reports its own
/// absence, not a zero.
#[derive(Debug, Clone)]
pub struct MetricsInputPlan {
    total_electric_power_slot: usize,
    total_gas_power_slot: Option<usize>,
    grid_power_slot: usize,
    pv_power_slot: Option<usize>,
    end_use_columns: Vec<(String, usize)>,
    setpoints: Option<SetpointInputs>,

    // Envelope component gain slots (optional -- verbosity >= 6)
    window_solar_w_slot: Option<usize>,
    infiltration_w_slot: Option<usize>,
    interior_lwr_w_slot: Option<usize>,
    internal_gains_w_slot: Option<usize>,
    opaque_conduction_w_slot: Option<usize>,
    window_conduction_w_slot: Option<usize>,
    internal_mass_w_slot: Option<usize>,
    forced_ventilation_w_slot: Option<usize>,
    natural_ventilation_w_slot: Option<usize>,
    duct_loss_w_slot: Option<usize>,
    // HVAC thermal delivered slots (verbosity >= 4)
    hvac_heating_delivered_w_slot: Option<usize>,
    hvac_cooling_delivered_w_slot: Option<usize>,
    // HVAC electric power and battery slots (discovered from end-use naming)
    hvac_heating_kw_slot: Option<usize>,
    hvac_cooling_kw_slot: Option<usize>,
    battery_kw_slot: Option<usize>,

    /// Resolved per-zone metrics inputs. Empty for single-zone plans.
    pub zone_inputs: Vec<ZoneMetricInputs>,
    #[cfg(feature = "observe")]
    end_use_equipment_counts: BTreeMap<String, usize>,
}

impl MetricsInputPlan {
    /// Builds the plan from the producer surface's variable names, in
    /// producer-slot order, the simulation config, and the catalogue's
    /// typed equipment end-use table.
    ///
    /// # Errors
    ///
    /// [`MetricsError::MissingRequiredColumn`] when the surface carries no
    /// total electric power column (the metrics' one required input), and
    /// when an HVAC aggregate column is missing while per-equipment columns
    /// for that end use exist (schema drift: the aggregate metric would
    /// silently read zero); [`MetricsError::InvalidSetpointDeadband`] when
    /// the config's deadband is negative or non-finite.
    pub fn build(
        available: &[String],
        config: &SimulationConfig,
        equipment_end_uses: &[(String, EndUse)],
    ) -> Result<Self, MetricsError> {
        Self::build_from_names(available, config.setpoint_deadband_c, equipment_end_uses)
    }

    /// Builds the plan with explicit multi-zone metadata resolved at roster
    /// freeze. Empty `zones` keeps the single-zone plan and legacy metrics
    /// path unchanged.
    pub fn build_with_zones(
        available: &[String],
        config: &SimulationConfig,
        equipment_end_uses: &[(String, EndUse)],
        zones: &[ZoneMetricSpec],
    ) -> Result<Self, MetricsError> {
        Self::build_from_names_with_zones(
            available,
            config.setpoint_deadband_c,
            equipment_end_uses,
            zones,
        )
    }

    /// Builds the plan from column names, with the thermostat deadband
    /// given directly: the table feed's constructor, carrying the config
    /// field's value the caller read (`None` resolves to
    /// [`DEFAULT_SETPOINT_DEADBAND_C`], as-in-run). The equipment end-use
    /// table is the catalogue's [`Catalogue::equipment_declared_end_uses`]:
    /// the classification of the per-equipment columns into end uses is the
    /// declaration's, never the column name's.
    ///
    /// # Errors
    ///
    /// [`MetricsError::InvalidSetpointDeadband`] when the deadband is
    /// negative or non-finite (the plan fails closed rather than evaluating
    /// a band it cannot trust), and the errors [`Self::build`] documents.
    pub fn build_from_names(
        available: &[String],
        setpoint_deadband_c: Option<f64>,
        equipment_end_uses: &[(String, EndUse)],
    ) -> Result<Self, MetricsError> {
        Self::build_from_names_with_zones(available, setpoint_deadband_c, equipment_end_uses, &[])
    }

    /// Builds the plan from column names with explicit multi-zone metadata.
    pub fn build_from_names_with_zones(
        available: &[String],
        setpoint_deadband_c: Option<f64>,
        equipment_end_uses: &[(String, EndUse)],
        zones: &[ZoneMetricSpec],
    ) -> Result<Self, MetricsError> {
        let total_electric_power_slot = required_slot(available, TOTAL_ELECTRIC_POWER_KW)?;
        let total_gas_power_slot = optional_slot(available, &[TOTAL_GAS_POWER_THERMS])?;
        let grid_power_slot = optional_slot(available, &[GRID_ELECTRIC_POWER_KW])?
            .unwrap_or(total_electric_power_slot);
        let pv_power_slot = optional_slot(available, &["PV End Use Electric Power (kW)"])?;

        let end_use_columns =
            discover_end_use_slots(available, total_electric_power_slot, grid_power_slot)?;
        if let Some(deadband_c) = setpoint_deadband_c
            && (!deadband_c.is_finite() || deadband_c < 0.0)
        {
            return Err(MetricsError::InvalidSetpointDeadband(
                deadband_c.to_string(),
            ));
        }
        let setpoints = discover_setpoint_inputs(available, setpoint_deadband_c)?;

        // Optional envelope component gain columns (verbosity >= 6).
        let window_solar_w_slot = optional_slot(available, &["Window Transmitted Solar Gain (W)"])?;
        let infiltration_w_slot =
            optional_slot(available, &["Infiltration Heat Gain - Indoor (W)"])?;
        let interior_lwr_w_slot =
            optional_slot(available, &["Interior LWR Exchange - Indoor (W)"])?;
        let internal_gains_w_slot = optional_slot(available, &["Internal Heat Gain - Indoor (W)"])?;
        let opaque_conduction_w_slot =
            optional_slot(available, &["Opaque Surface Heat Gain - Indoor (W)"])?;
        let window_conduction_w_slot =
            optional_slot(available, &["Window Heat Gain - Indoor (W)"])?;
        let internal_mass_w_slot =
            optional_slot(available, &["Internal Mass Heat Gain - Indoor (W)"])?;
        let forced_ventilation_w_slot =
            optional_slot(available, &["Forced Ventilation Heat Gain - Indoor (W)"])?;
        let natural_ventilation_w_slot =
            optional_slot(available, &["Natural Ventilation Heat Gain - Indoor (W)"])?;
        let duct_loss_w_slot = optional_slot(available, &["Duct Loss Heat Gain - Indoor (W)"])?;

        // HVAC thermal delivered columns (verbosity >= 4).
        let hvac_heating_delivered_w_slot =
            optional_slot(available, &["HVAC Heating Delivered (W)"])?;
        let hvac_cooling_delivered_w_slot =
            optional_slot(available, &["HVAC Cooling Delivered (W)"])?;

        // HVAC electric power and battery columns from end-use naming.
        let hvac_heating_kw_slot =
            optional_slot(available, &["HVAC Heating End Use Electric Power (kW)"])?;
        let hvac_cooling_kw_slot =
            optional_slot(available, &["HVAC Cooling End Use Electric Power (kW)"])?;
        let battery_kw_slot = optional_slot(available, &["Battery End Use Electric Power (kW)"])?;

        // A missing HVAC aggregate column while per-equipment columns for
        // that end use exist is schema drift: the aggregate metric would
        // silently read zero. The equipment-for-end-use test reads the
        // catalogue's typed end-use table, never the column names.
        {
            let has_hvac_heating_equipment = equipment_end_uses_have(
                equipment_end_uses,
                available,
                &hares_types::EndUse::HVAC_HEATING,
            );
            let has_hvac_cooling_equipment = equipment_end_uses_have(
                equipment_end_uses,
                available,
                &hares_types::EndUse::HVAC_COOLING,
            );

            if hvac_heating_kw_slot.is_none() && has_hvac_heating_equipment {
                return Err(MetricsError::MissingRequiredColumn(
                    "HVAC Heating End Use Electric Power (kW)".to_string(),
                ));
            }
            if hvac_cooling_kw_slot.is_none() && has_hvac_cooling_equipment {
                return Err(MetricsError::MissingRequiredColumn(
                    "HVAC Cooling End Use Electric Power (kW)".to_string(),
                ));
            }
        }

        let deadband_c = setpoint_deadband_c.unwrap_or(DEFAULT_SETPOINT_DEADBAND_C);
        let zone_inputs = build_zone_metric_inputs(available, zones, deadband_c)?;

        Ok(Self {
            total_electric_power_slot,
            total_gas_power_slot,
            grid_power_slot,
            pv_power_slot,
            end_use_columns,
            setpoints,
            zone_inputs,
            window_solar_w_slot,
            infiltration_w_slot,
            interior_lwr_w_slot,
            internal_gains_w_slot,
            opaque_conduction_w_slot,
            window_conduction_w_slot,
            internal_mass_w_slot,
            forced_ventilation_w_slot,
            natural_ventilation_w_slot,
            duct_loss_w_slot,
            hvac_heating_delivered_w_slot,
            hvac_cooling_delivered_w_slot,
            hvac_heating_kw_slot,
            hvac_cooling_kw_slot,
            battery_kw_slot,
            #[cfg(feature = "observe")]
            end_use_equipment_counts: compute_equipment_counts(equipment_end_uses, available),
        })
    }

    /// The input plan's resolved slots, as the checkpoint section's plan
    /// half; the counterpart a restore compares the rebuilt plan against.
    #[must_use]
    pub fn snapshot(&self) -> MetricsPlanSnapshot {
        MetricsPlanSnapshot {
            total_electric_power_slot: self.total_electric_power_slot,
            total_gas_power_slot: self.total_gas_power_slot,
            grid_power_slot: self.grid_power_slot,
            pv_power_slot: self.pv_power_slot,
            end_use_columns: self.end_use_columns.clone(),
            setpoints: self
                .setpoints
                .as_ref()
                .map(|setpoints| MetricsSetpointSnapshot {
                    heating: AxisSetpointSnapshot {
                        scheduled_slot: setpoints.heating.scheduled_slot,
                        runtime_slot: setpoints.heating.runtime_slot,
                    },
                    cooling: AxisSetpointSnapshot {
                        scheduled_slot: setpoints.cooling.scheduled_slot,
                        runtime_slot: setpoints.cooling.runtime_slot,
                    },
                    zone_temperature_slot: setpoints.zone_temperature_slot,
                    deadband_c: setpoints.deadband_c,
                }),
            window_solar_w_slot: self.window_solar_w_slot,
            infiltration_w_slot: self.infiltration_w_slot,
            interior_lwr_w_slot: self.interior_lwr_w_slot,
            internal_gains_w_slot: self.internal_gains_w_slot,
            opaque_conduction_w_slot: self.opaque_conduction_w_slot,
            window_conduction_w_slot: self.window_conduction_w_slot,
            internal_mass_w_slot: self.internal_mass_w_slot,
            forced_ventilation_w_slot: self.forced_ventilation_w_slot,
            natural_ventilation_w_slot: self.natural_ventilation_w_slot,
            duct_loss_w_slot: self.duct_loss_w_slot,
            hvac_heating_delivered_w_slot: self.hvac_heating_delivered_w_slot,
            hvac_cooling_delivered_w_slot: self.hvac_cooling_delivered_w_slot,
            hvac_heating_kw_slot: self.hvac_heating_kw_slot,
            hvac_cooling_kw_slot: self.hvac_cooling_kw_slot,
            battery_kw_slot: self.battery_kw_slot,
            zone_inputs: self.zone_inputs.clone(),
        }
    }

    /// The distinct end-use keys the plan's columns fold into, in ascending
    /// order, and each column's `(producer slot, dense key index)` binding in
    /// plan order. Several columns may share a key (they accumulate into one
    /// dense slot, in this order).
    fn end_use_slots(&self) -> (Vec<String>, Vec<(usize, usize)>) {
        let mut keys: Vec<String> = self
            .end_use_columns
            .iter()
            .map(|(key, _)| key.clone())
            .collect();
        keys.sort();
        keys.dedup();
        let bindings = self
            .end_use_columns
            .iter()
            .map(|(key, slot)| {
                let index = keys
                    .binary_search(key)
                    .expect("the key is in the canonical set collected above");
                (*slot, index)
            })
            .collect();
        (keys, bindings)
    }

    /// Whether the plan carries any envelope gain column: the gate
    /// `finish` uses to decide whether an envelope load block exists.
    fn has_envelope_columns(&self) -> bool {
        self.window_solar_w_slot.is_some()
            || self.infiltration_w_slot.is_some()
            || self.interior_lwr_w_slot.is_some()
            || self.internal_gains_w_slot.is_some()
            || self.opaque_conduction_w_slot.is_some()
            || self.window_conduction_w_slot.is_some()
            || self.internal_mass_w_slot.is_some()
            || self.forced_ventilation_w_slot.is_some()
            || self.natural_ventilation_w_slot.is_some()
            || self.duct_loss_w_slot.is_some()
            || self.hvac_heating_delivered_w_slot.is_some()
            || self.hvac_cooling_delivered_w_slot.is_some()
    }

    /// Validates that `next` can replace this plan without mixing producer
    /// columns in the scalar accumulators: a slot this plan already resolved
    /// cannot move or disappear, because every scalar, envelope, HVAC,
    /// battery and comfort accumulator was fed from that column. A slot this
    /// plan left unresolved (`None`) may gain a column when the extended
    /// producer surface introduces the capability.
    fn validate_evolution_to(&self, next: &Self) -> Result<(), MetricsError> {
        if next.total_electric_power_slot != self.total_electric_power_slot {
            return Err(MetricsError::IncompatiblePlan(format!(
                "total electric power moved from producer slot {} to {}",
                self.total_electric_power_slot, next.total_electric_power_slot
            )));
        }
        if next.grid_power_slot != self.grid_power_slot {
            return Err(MetricsError::IncompatiblePlan(format!(
                "grid power moved from producer slot {} to {}",
                self.grid_power_slot, next.grid_power_slot
            )));
        }
        let stable = |old: Option<usize>, new: Option<usize>, name: &str| {
            if let Some(slot) = old
                && new != Some(slot)
            {
                return Err(MetricsError::IncompatiblePlan(format!(
                    "resolved input `{name}` moved from producer slot {slot} to {new:?}"
                )));
            }
            Ok(())
        };
        // An end-use-derived capability column can leave the evolved plan
        // when the mid-run mutation removes that end use's last equipment:
        // its historical accumulators stay, and a column that remains must
        // stay at the same slot. Every other resolved input must remain.
        let end_use_derived = |old: Option<usize>, new: Option<usize>, name: &str| match (old, new)
        {
            (Some(slot), Some(next)) if slot != next => Err(MetricsError::IncompatiblePlan(
                format!("resolved input `{name}` moved from producer slot {slot} to {next}"),
            )),
            _ => Ok(()),
        };
        stable(
            self.total_gas_power_slot,
            next.total_gas_power_slot,
            "total gas power",
        )?;
        end_use_derived(self.pv_power_slot, next.pv_power_slot, "PV power")?;
        stable(
            self.window_solar_w_slot,
            next.window_solar_w_slot,
            "window solar gain",
        )?;
        stable(
            self.infiltration_w_slot,
            next.infiltration_w_slot,
            "infiltration gain",
        )?;
        stable(
            self.interior_lwr_w_slot,
            next.interior_lwr_w_slot,
            "interior LWR exchange",
        )?;
        stable(
            self.internal_gains_w_slot,
            next.internal_gains_w_slot,
            "internal gains",
        )?;
        stable(
            self.opaque_conduction_w_slot,
            next.opaque_conduction_w_slot,
            "opaque conduction gain",
        )?;
        stable(
            self.window_conduction_w_slot,
            next.window_conduction_w_slot,
            "window conduction gain",
        )?;
        stable(
            self.internal_mass_w_slot,
            next.internal_mass_w_slot,
            "internal mass gain",
        )?;
        stable(
            self.forced_ventilation_w_slot,
            next.forced_ventilation_w_slot,
            "forced ventilation gain",
        )?;
        stable(
            self.natural_ventilation_w_slot,
            next.natural_ventilation_w_slot,
            "natural ventilation gain",
        )?;
        stable(
            self.duct_loss_w_slot,
            next.duct_loss_w_slot,
            "duct loss gain",
        )?;
        stable(
            self.hvac_heating_delivered_w_slot,
            next.hvac_heating_delivered_w_slot,
            "HVAC heating delivered",
        )?;
        stable(
            self.hvac_cooling_delivered_w_slot,
            next.hvac_cooling_delivered_w_slot,
            "HVAC cooling delivered",
        )?;
        end_use_derived(
            self.hvac_heating_kw_slot,
            next.hvac_heating_kw_slot,
            "HVAC heating electric power",
        )?;
        end_use_derived(
            self.hvac_cooling_kw_slot,
            next.hvac_cooling_kw_slot,
            "HVAC cooling electric power",
        )?;
        end_use_derived(
            self.battery_kw_slot,
            next.battery_kw_slot,
            "battery electric power",
        )?;
        match (&self.setpoints, &next.setpoints) {
            (Some(_), None) => {
                return Err(MetricsError::IncompatiblePlan(
                    "the setpoint inputs disappeared from the evolved plan".to_string(),
                ));
            }
            (Some(old), Some(new)) => {
                if old.zone_temperature_slot != new.zone_temperature_slot {
                    return Err(MetricsError::IncompatiblePlan(format!(
                        "indoor temperature moved from producer slot {} to {}",
                        old.zone_temperature_slot, new.zone_temperature_slot
                    )));
                }
                if old.deadband_c.to_bits() != new.deadband_c.to_bits() {
                    return Err(MetricsError::IncompatiblePlan(format!(
                        "setpoint deadband changed from {} to {} across accumulators",
                        old.deadband_c, new.deadband_c
                    )));
                }
                for (axis, old_axis, new_axis) in [
                    ("heating", &old.heating, &new.heating),
                    ("cooling", &old.cooling, &new.cooling),
                ] {
                    stable(
                        old_axis.scheduled_slot,
                        new_axis.scheduled_slot,
                        &format!("{axis} scheduled setpoint"),
                    )?;
                    stable(
                        old_axis.runtime_slot,
                        new_axis.runtime_slot,
                        &format!("{axis} runtime setpoint"),
                    )?;
                }
            }
            (None, _) => {}
        }
        if !self.zone_inputs.is_empty() || !next.zone_inputs.is_empty() {
            if self.zone_inputs.len() != next.zone_inputs.len() {
                return Err(MetricsError::IncompatiblePlan(format!(
                    "zone metrics inputs changed from {} to {} zones",
                    self.zone_inputs.len(),
                    next.zone_inputs.len()
                )));
            }
            for (old, new) in self.zone_inputs.iter().zip(&next.zone_inputs) {
                if old.zone_key != new.zone_key
                    || old.display_name != new.display_name
                    || old.zone_id != new.zone_id
                    || old.floor_area_m2.to_bits() != new.floor_area_m2.to_bits()
                    || old.is_conditioned != new.is_conditioned
                    || old.multi_head != new.multi_head
                    || old.deadband_c.to_bits() != new.deadband_c.to_bits()
                {
                    return Err(MetricsError::IncompatiblePlan(format!(
                        "zone metrics metadata changed for zone '{}'",
                        old.zone_key
                    )));
                }
                if old.temperature_slot != new.temperature_slot
                    || old.heating != new.heating
                    || old.cooling != new.cooling
                    || old.envelope != new.envelope
                    || old.multi_head_hvac_electric != new.multi_head_hvac_electric
                    || old.multi_head_unmet_heating != new.multi_head_unmet_heating
                    || old.multi_head_unmet_cooling != new.multi_head_unmet_cooling
                {
                    return Err(MetricsError::IncompatiblePlan(format!(
                        "zone metrics input slots changed for zone '{}'",
                        old.zone_key
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The metrics input plan's resolved slots, as a checkpoint section: the
/// plan a resumed run rebuilds must resolve exactly this, or the
/// checkpoint's accumulators were fed from a different producer surface
/// and its totals would mix two schemas' columns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsPlanSnapshot {
    pub total_electric_power_slot: usize,
    pub total_gas_power_slot: Option<usize>,
    pub grid_power_slot: usize,
    pub pv_power_slot: Option<usize>,
    pub end_use_columns: Vec<(String, usize)>,
    /// The legacy building-level setpoint chain, scored only on single-zone
    /// runs (multi-zone runs score conditioned zones with setpoint columns).
    pub setpoints: Option<MetricsSetpointSnapshot>,
    pub window_solar_w_slot: Option<usize>,
    pub infiltration_w_slot: Option<usize>,
    pub interior_lwr_w_slot: Option<usize>,
    pub internal_gains_w_slot: Option<usize>,
    pub opaque_conduction_w_slot: Option<usize>,
    pub window_conduction_w_slot: Option<usize>,
    pub internal_mass_w_slot: Option<usize>,
    pub forced_ventilation_w_slot: Option<usize>,
    pub natural_ventilation_w_slot: Option<usize>,
    pub duct_loss_w_slot: Option<usize>,
    pub hvac_heating_delivered_w_slot: Option<usize>,
    pub hvac_cooling_delivered_w_slot: Option<usize>,
    pub hvac_heating_kw_slot: Option<usize>,
    pub hvac_cooling_kw_slot: Option<usize>,
    pub battery_kw_slot: Option<usize>,
    /// Resolved per-zone inputs and area weights, empty for single-zone runs.
    pub zone_inputs: Vec<ZoneMetricInputs>,
}

/// The setpoint inputs' resolved slots, as part of [`MetricsPlanSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsSetpointSnapshot {
    pub heating: AxisSetpointSnapshot,
    pub cooling: AxisSetpointSnapshot,
    pub zone_temperature_slot: usize,
    pub deadband_c: f64,
}

/// One thermostat axis's scheduled and runtime setpoint slots, as part of
/// [`MetricsSetpointSnapshot`]. A slot is `None` when the producer surface
/// carries no column for that tier.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AxisSetpointSnapshot {
    pub scheduled_slot: Option<usize>,
    pub runtime_slot: Option<usize>,
}

/// The metrics accumulator's mutable state, exact at the checkpoint step:
/// the section a checkpoint restores so a resumed run's metrics finalize
/// to the continuous run's, every float on bits.
///
/// A non-finite peak value is the one state the JSON cannot carry: the
/// calculator's dense peak slots hold a `NEG_INFINITY` sentinel for
/// every end use that has read no finite power yet, so peaks travel as
/// `Option<f64>` with `None` for a non-finite value (the sentinel; no
/// other non-finite can sit there, and a non-finite accumulator elsewhere
/// fails the run).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsAccumulatorsSnapshot {
    pub total_electric_energy_j: f64,
    pub total_gas_energy_j: f64,
    pub total_consumption_j: f64,
    pub total_pv_generation_j_abs: f64,
    pub peak_import_w: f64,
    pub peak_export_w: f64,
    pub energy_by_end_use: BTreeMap<String, f64>,
    pub peak_by_end_use: BTreeMap<String, Option<f64>>,
    pub comfort_step_count: f64,
    pub unmet_step_count: f64,
    pub rolling_peak: MetricsRollingPeakSnapshot,
    pub envelope_window_solar_j: f64,
    pub envelope_opaque_conduction_j: f64,
    pub envelope_window_conduction_j: f64,
    pub envelope_internal_mass_j: f64,
    pub envelope_interior_lwr_j: f64,
    pub envelope_infiltration_j: f64,
    pub envelope_ventilation_j: f64,
    pub envelope_hvac_heating_j: f64,
    pub envelope_hvac_cooling_j: f64,
    pub envelope_internal_gains_j: f64,
    pub envelope_duct_loss_j: f64,
    pub hvac_heating_electric_j: f64,
    pub hvac_cooling_electric_j: f64,
    pub hvac_heating_active_steps: u64,
    pub hvac_cooling_active_steps: u64,
    pub battery_energy_in_j: f64,
    pub battery_energy_out_j: f64,
    pub total_row_count: u64,
    /// Rows where at least one scored setpoint chain/axis carried partial
    /// (valid but non-finite) telemetry; counted once per row. Scored chains
    /// are the single-zone building-level chain when present, or multi-zone
    /// conditioned zones with declared setpoint columns only.
    pub setpoint_partial_row_count: u64,
    pub saw_setpoint_value: bool,
    pub nan_step_count: u64,
    /// Per-zone accumulators, parallel to the plan's `zone_inputs`.
    pub zone_accumulators: Vec<ZoneMetricAccumulatorSnapshot>,
}

/// The rolling peak buffer's ring state, as part of
/// [`MetricsAccumulatorsSnapshot`]. The window sizes are derived from the
/// time resolution the fresh calculator is built with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsRollingPeakSnapshot {
    pub buffer: Vec<f64>,
    pub head: usize,
    pub count: usize,
    pub peak_15min_w: f64,
    pub peak_30min_w: f64,
    pub peak_60min_w: f64,
}

/// The run metrics' checkpoint section: the input plan's resolved slots
/// and the accumulator state, present exactly when the run requested
/// metrics. The time resolution travels with it: the input plan is
/// resolution-free and two resolutions can size the rolling peak's ring
/// identically, so the resolution is the one gate a plan-and-ring
/// comparison cannot stand in for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub plan: MetricsPlanSnapshot,
    pub accumulators: MetricsAccumulatorsSnapshot,
    pub time_res_secs: u32,
}

impl MetricsSnapshot {
    /// Rejects non-finite values in every floating-point accumulator,
    /// including the dense end-use maps and rolling ring. This context-free
    /// check is shared by the checkpoint codec and calculator restore.
    ///
    /// # Errors
    ///
    /// [`MetricsError::Snapshot`] naming the first non-finite field.
    pub fn validate_finite(&self) -> Result<(), MetricsError> {
        let restored = &self.accumulators;
        for (field, value) in [
            ("total_electric_energy_j", restored.total_electric_energy_j),
            ("total_gas_energy_j", restored.total_gas_energy_j),
            ("total_consumption_j", restored.total_consumption_j),
            (
                "total_pv_generation_j_abs",
                restored.total_pv_generation_j_abs,
            ),
            ("peak_import_w", restored.peak_import_w),
            ("peak_export_w", restored.peak_export_w),
            ("comfort_step_count", restored.comfort_step_count),
            ("unmet_step_count", restored.unmet_step_count),
            ("envelope_window_solar_j", restored.envelope_window_solar_j),
            (
                "envelope_opaque_conduction_j",
                restored.envelope_opaque_conduction_j,
            ),
            (
                "envelope_window_conduction_j",
                restored.envelope_window_conduction_j,
            ),
            (
                "envelope_internal_mass_j",
                restored.envelope_internal_mass_j,
            ),
            ("envelope_interior_lwr_j", restored.envelope_interior_lwr_j),
            ("envelope_infiltration_j", restored.envelope_infiltration_j),
            ("envelope_ventilation_j", restored.envelope_ventilation_j),
            ("envelope_hvac_heating_j", restored.envelope_hvac_heating_j),
            ("envelope_hvac_cooling_j", restored.envelope_hvac_cooling_j),
            (
                "envelope_internal_gains_j",
                restored.envelope_internal_gains_j,
            ),
            ("envelope_duct_loss_j", restored.envelope_duct_loss_j),
            ("hvac_heating_electric_j", restored.hvac_heating_electric_j),
            ("hvac_cooling_electric_j", restored.hvac_cooling_electric_j),
            ("battery_energy_in_j", restored.battery_energy_in_j),
            ("battery_energy_out_j", restored.battery_energy_out_j),
            (
                "rolling_peak.peak_15min_w",
                restored.rolling_peak.peak_15min_w,
            ),
            (
                "rolling_peak.peak_30min_w",
                restored.rolling_peak.peak_30min_w,
            ),
            (
                "rolling_peak.peak_60min_w",
                restored.rolling_peak.peak_60min_w,
            ),
        ] {
            if !value.is_finite() {
                return Err(MetricsError::Snapshot(format!(
                    "metrics accumulator `{field}` is non-finite ({value})"
                )));
            }
        }
        for (key, value) in &restored.energy_by_end_use {
            if !value.is_finite() {
                return Err(MetricsError::Snapshot(format!(
                    "metrics accumulator `energy_by_end_use.{key}` is non-finite ({value})"
                )));
            }
        }
        for (key, value) in restored
            .peak_by_end_use
            .iter()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
        {
            if !value.is_finite() {
                return Err(MetricsError::Snapshot(format!(
                    "metrics accumulator `peak_by_end_use.{key}` is non-finite ({value})"
                )));
            }
        }
        for (index, value) in restored.rolling_peak.buffer.iter().enumerate() {
            if !value.is_finite() {
                return Err(MetricsError::Snapshot(format!(
                    "metrics accumulator `rolling_peak.buffer[{index}]` is non-finite ({value})"
                )));
            }
        }
        for (i, zone) in restored.zone_accumulators.iter().enumerate() {
            for (field, value) in [
                ("sum_temp_c", zone.sum_temp_c),
                ("comfort_step_count", zone.comfort_step_count),
                ("unmet_step_count", zone.unmet_step_count),
                ("unmet_heating_step_count", zone.unmet_heating_step_count),
                ("unmet_cooling_step_count", zone.unmet_cooling_step_count),
                ("envelope_window_solar_j", zone.envelope_window_solar_j),
                ("envelope_wall_j", zone.envelope_wall_j),
                ("envelope_floor_j", zone.envelope_floor_j),
                ("envelope_roof_j", zone.envelope_roof_j),
                ("envelope_window_j", zone.envelope_window_j),
                ("envelope_internal_mass_j", zone.envelope_internal_mass_j),
                ("envelope_infiltration_j", zone.envelope_infiltration_j),
                ("envelope_ventilation_j", zone.envelope_ventilation_j),
                ("envelope_interior_lwr_j", zone.envelope_interior_lwr_j),
                ("envelope_internal_gains_j", zone.envelope_internal_gains_j),
                ("envelope_hvac_heating_j", zone.envelope_hvac_heating_j),
                ("envelope_hvac_cooling_j", zone.envelope_hvac_cooling_j),
                (
                    "envelope_interzone_partition_j",
                    zone.envelope_interzone_partition_j,
                ),
                (
                    "envelope_interzone_sensible_j",
                    zone.envelope_interzone_sensible_j,
                ),
            ] {
                if !value.is_finite() {
                    return Err(MetricsError::Snapshot(format!(
                        "zone_accumulators[{i}].{field} is not finite: {value}"
                    )));
                }
            }
            for (field, value) in [
                ("hvac_electric_j", zone.hvac_electric_j),
                ("unmet_heating_j", zone.unmet_heating_j),
                ("unmet_cooling_j", zone.unmet_cooling_j),
            ] {
                if !value.is_finite() {
                    return Err(MetricsError::Snapshot(format!(
                        "zone_accumulators[{i}].{field} is not finite: {value}"
                    )));
                }
                if value < 0.0 {
                    return Err(MetricsError::Snapshot(format!(
                        "zone_accumulators[{i}].{field} is negative: {value}"
                    )));
                }
            }
            for (field, value) in [
                ("min_temp_c", zone.min_temp_c),
                ("max_temp_c", zone.max_temp_c),
            ] {
                if value.is_some_and(|value| !value.is_finite()) {
                    return Err(MetricsError::Snapshot(format!(
                        "zone_accumulators[{i}].{field} is not finite"
                    )));
                }
            }
            if zone
                .min_temp_c
                .zip(zone.max_temp_c)
                .is_some_and(|(min, max)| min > max)
            {
                return Err(MetricsError::Snapshot(format!(
                    "zone_accumulators[{i}] minimum temperature exceeds maximum"
                )));
            }
        }
        Ok(())
    }
}

/// Streaming post-processing calculator fed one row per step.
#[derive(Debug, Clone)]
pub struct MetricsCalculator {
    timestep_h: f64,
    timestep_s: f64,
    time_res_secs: u32,
    plan: MetricsInputPlan,

    total_electric_energy_j: f64,
    total_gas_energy_j: f64,
    total_consumption_j: f64,
    total_pv_generation_j_abs: f64,
    peak_import_w: f64,
    peak_export_w: f64,
    end_use_keys: Vec<String>,
    energy_by_end_use_j: Vec<f64>,
    peak_by_end_use_w: Vec<f64>,
    end_use_bindings: Vec<(usize, usize)>,
    comfort_step_count: f64,
    unmet_step_count: f64,
    zone_accumulators: Vec<ZoneMetricAccumulatorSnapshot>,
    rolling_peak: RollingPeakBuffer,

    // Envelope component load accumulators [W -> J over the step]
    envelope_window_solar_j: f64,
    envelope_opaque_conduction_j: f64,
    envelope_window_conduction_j: f64,
    envelope_internal_mass_j: f64,
    envelope_interior_lwr_j: f64,
    envelope_infiltration_j: f64,
    envelope_ventilation_j: f64,
    envelope_hvac_heating_j: f64,
    envelope_hvac_cooling_j: f64,
    envelope_internal_gains_j: f64,
    envelope_duct_loss_j: f64,
    has_envelope_columns: bool,

    // Efficiency accumulators
    hvac_heating_electric_j: f64,
    hvac_cooling_electric_j: f64,
    hvac_heating_active_steps: u64,
    hvac_cooling_active_steps: u64,
    battery_energy_in_j: f64,
    battery_energy_out_j: f64,

    // Seasonal COP guard thresholds, applied only at finish.
    cop_guards: HvacCopGuards,

    // Row counters for partial-setpoint diagnostics
    total_row_count: u64,
    setpoint_partial_row_count: u64,
    saw_setpoint_value: bool,

    // The calendar year the coverage reads: the run's start time in-run,
    // the table's first Time value for the table feed.
    coverage_year: i32,

    // Non-finite power value tracking
    nan_step_count: u64,
}

#[derive(Debug, Clone)]
struct SetpointInputs {
    heating: AxisSetpointInputs,
    cooling: AxisSetpointInputs,
    zone_temperature_slot: usize,
    deadband_c: f64,
}

#[derive(Debug, Clone, Copy)]
struct AxisSetpointInputs {
    scheduled_slot: Option<usize>,
    runtime_slot: Option<usize>,
}

/// One producer slot's reading, with the validity bit that says whether the
/// producer wrote it at all: the three states a raw `f64` cannot carry on
/// its own. `Null` is a cell the producer left unwritten (an inactive runtime
/// setpoint, an absent quantity); `Finite` is a real reading; `NonFinite` is
/// a written NaN or infinity, a sensor dropout distinct from a missing cell.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SlotValue {
    Null,
    Finite(f64),
    NonFinite,
}

impl SlotValue {
    /// The finite reading, or `None` for a null or non-finite slot: the
    /// read every accumulator branch that only wants a usable value takes.
    fn finite(self) -> Option<f64> {
        match self {
            SlotValue::Finite(value) => Some(value),
            SlotValue::Null | SlotValue::NonFinite => None,
        }
    }
}

/// One producer row with its validity, the accumulator's read surface.
/// `validity` is `None` when the caller carries no validity (the
/// compatibility `accumulate_row`, which treats every slot as written), or
/// the packed one-bit-per-slot words the row plan's writer hands over.
#[derive(Debug, Clone, Copy)]
struct RowView<'a> {
    row: &'a [f64],
    validity: Option<&'a [u64]>,
}

impl RowView<'_> {
    /// The slot's three-state reading.
    fn slot(&self, slot: usize) -> SlotValue {
        if let Some(validity) = self.validity {
            let word = validity[slot / u64::BITS as usize];
            if word & (1 << (slot % u64::BITS as usize)) == 0 {
                return SlotValue::Null;
            }
        }
        let value = self.row[slot];
        if value.is_finite() {
            SlotValue::Finite(value)
        } else {
            SlotValue::NonFinite
        }
    }

    /// The slot's finite reading, or `None` for a null or non-finite slot.
    fn finite(&self, slot: usize) -> Option<f64> {
        self.slot(slot).finite()
    }
}

impl MetricsCalculator {
    /// Build the metrics accumulator from a resolved input plan, the run's
    /// config deciding the coverage year (the leap-year normalisation's
    /// calendar year) and the seasonal COP guard thresholds.
    ///
    /// # Errors
    ///
    /// [`MetricsError::InvalidTimeResolution`] for a zero time resolution,
    /// and [`MetricsError::InvalidCopGuards`] for a guard threshold the
    /// config carries that is not a valid bound.
    pub fn new(
        plan: MetricsInputPlan,
        time_res_secs: u32,
        config: &SimulationConfig,
    ) -> Result<Self, MetricsError> {
        let cop_guards = HvacCopGuards {
            min_runtime_fraction: config.metrics_min_hvac_runtime_fraction,
            min_delivered_j: config.metrics_min_hvac_delivered_j,
        };
        Self::for_coverage_year_with_guards(
            plan,
            time_res_secs,
            config.start_time.year(),
            cop_guards,
        )
    }

    /// Convenience constructor building the accumulator with the coverage year
    /// given directly and [`HvacCopGuards::default()`] thresholds (delegates
    /// to [`Self::for_coverage_year_with_guards`]).
    ///
    /// # Errors
    ///
    /// [`MetricsError::InvalidTimeResolution`] for a zero time resolution.
    pub fn for_coverage_year(
        plan: MetricsInputPlan,
        time_res_secs: u32,
        coverage_year: i32,
    ) -> Result<Self, MetricsError> {
        Self::for_coverage_year_with_guards(
            plan,
            time_res_secs,
            coverage_year,
            HvacCopGuards::default(),
        )
    }

    /// Build the accumulator with the coverage year and the seasonal COP
    /// guard thresholds given directly: the table feed's constructor, with the
    /// year of the table's first `Time` value standing in for the run's start
    /// time.
    ///
    /// # Errors
    ///
    /// [`MetricsError::InvalidTimeResolution`] for a zero time resolution,
    /// and [`MetricsError::InvalidCopGuards`] for a guard threshold that is
    /// not a valid bound.
    pub fn for_coverage_year_with_guards(
        plan: MetricsInputPlan,
        time_res_secs: u32,
        coverage_year: i32,
        cop_guards: HvacCopGuards,
    ) -> Result<Self, MetricsError> {
        if time_res_secs == 0 {
            return Err(MetricsError::InvalidTimeResolution);
        }
        cop_guards.validate()?;

        let timestep_h = f64::from(time_res_secs) / 3600.0;
        let timestep_s = f64::from(time_res_secs);
        let (end_use_keys, end_use_bindings) = plan.end_use_slots();
        let energy_by_end_use_j = vec![0.0; end_use_keys.len()];
        let peak_by_end_use_w = vec![f64::NEG_INFINITY; end_use_keys.len()];
        let rolling_peak = RollingPeakBuffer::new(timestep_h);

        let has_envelope_columns = plan.has_envelope_columns();
        let zone_accumulators: Vec<ZoneMetricAccumulatorSnapshot> = plan
            .zone_inputs
            .iter()
            .map(|zone| ZoneMetricAccumulatorSnapshot {
                zone_key: zone.zone_key.clone(),
                ..ZoneMetricAccumulatorSnapshot::default()
            })
            .collect();

        Ok(Self {
            timestep_h,
            timestep_s,
            time_res_secs,
            plan,
            total_electric_energy_j: 0.0,
            total_gas_energy_j: 0.0,
            total_consumption_j: 0.0,
            total_pv_generation_j_abs: 0.0,
            peak_import_w: 0.0,
            peak_export_w: 0.0,
            end_use_keys,
            energy_by_end_use_j,
            peak_by_end_use_w,
            end_use_bindings,
            comfort_step_count: 0.0,
            unmet_step_count: 0.0,
            zone_accumulators,
            rolling_peak,
            envelope_window_solar_j: 0.0,
            envelope_opaque_conduction_j: 0.0,
            envelope_window_conduction_j: 0.0,
            envelope_internal_mass_j: 0.0,
            envelope_interior_lwr_j: 0.0,
            envelope_infiltration_j: 0.0,
            envelope_ventilation_j: 0.0,
            envelope_hvac_heating_j: 0.0,
            envelope_hvac_cooling_j: 0.0,
            envelope_internal_gains_j: 0.0,
            envelope_duct_loss_j: 0.0,
            has_envelope_columns,
            hvac_heating_electric_j: 0.0,
            hvac_cooling_electric_j: 0.0,
            hvac_heating_active_steps: 0,
            hvac_cooling_active_steps: 0,
            battery_energy_in_j: 0.0,
            battery_energy_out_j: 0.0,
            cop_guards,
            total_row_count: 0,
            setpoint_partial_row_count: 0,
            saw_setpoint_value: false,
            coverage_year,
            nan_step_count: 0,
        })
    }

    /// The rows fed so far: one per step of the run.
    #[must_use]
    pub fn rows_fed(&self) -> u64 {
        self.total_row_count
    }

    /// One comfort or unmet-hour total as the run reports it: `None` until
    /// the run wrote a finite setpoint value (a free-floating home with no
    /// HVAC never does), and `Some(hours)` from then on, including `Some(0.0)`
    /// for an all-disabled run whose steps have no active band.
    fn setpoint_metric(&self, step_count: f64) -> Option<f64> {
        (self.plan.setpoints.is_some() && self.saw_setpoint_value)
            .then_some(step_count * self.timestep_h)
    }

    /// The accumulator's full mutable state, exact at the current step,
    /// with the input plan's resolved slots: the run metrics' checkpoint
    /// section. The counterpart of [`Self::apply_snapshot`].
    #[must_use]
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            plan: self.plan.snapshot(),
            time_res_secs: self.time_res_secs,
            accumulators: MetricsAccumulatorsSnapshot {
                total_electric_energy_j: self.total_electric_energy_j,
                total_gas_energy_j: self.total_gas_energy_j,
                total_consumption_j: self.total_consumption_j,
                total_pv_generation_j_abs: self.total_pv_generation_j_abs,
                peak_import_w: self.peak_import_w,
                peak_export_w: self.peak_export_w,
                energy_by_end_use: self
                    .end_use_keys
                    .iter()
                    .cloned()
                    .zip(self.energy_by_end_use_j.iter().copied())
                    .collect(),
                peak_by_end_use: self
                    .end_use_keys
                    .iter()
                    .cloned()
                    .zip(self.peak_by_end_use_w.iter().map(|peak| peak_finite(*peak)))
                    .collect(),
                comfort_step_count: self.comfort_step_count,
                unmet_step_count: self.unmet_step_count,
                rolling_peak: self.rolling_peak.snapshot(),
                envelope_window_solar_j: self.envelope_window_solar_j,
                envelope_opaque_conduction_j: self.envelope_opaque_conduction_j,
                envelope_window_conduction_j: self.envelope_window_conduction_j,
                envelope_internal_mass_j: self.envelope_internal_mass_j,
                envelope_interior_lwr_j: self.envelope_interior_lwr_j,
                envelope_infiltration_j: self.envelope_infiltration_j,
                envelope_ventilation_j: self.envelope_ventilation_j,
                envelope_hvac_heating_j: self.envelope_hvac_heating_j,
                envelope_hvac_cooling_j: self.envelope_hvac_cooling_j,
                envelope_internal_gains_j: self.envelope_internal_gains_j,
                envelope_duct_loss_j: self.envelope_duct_loss_j,
                hvac_heating_electric_j: self.hvac_heating_electric_j,
                hvac_cooling_electric_j: self.hvac_cooling_electric_j,
                hvac_heating_active_steps: self.hvac_heating_active_steps,
                hvac_cooling_active_steps: self.hvac_cooling_active_steps,
                battery_energy_in_j: self.battery_energy_in_j,
                battery_energy_out_j: self.battery_energy_out_j,
                total_row_count: self.total_row_count,
                setpoint_partial_row_count: self.setpoint_partial_row_count,
                saw_setpoint_value: self.saw_setpoint_value,
                nan_step_count: self.nan_step_count,
                zone_accumulators: self.zone_accumulators.clone(),
            },
        }
    }

    /// Validates a checkpoint's metrics section against this calculator
    /// before any state changes: the input plan matches this run's resolved
    /// producer slots and setpoint deadband, the time resolution is this run's,
    /// the rolling peak's ring is the length this resolution produces with a
    /// position and count inside it, every per-row step and row counter fits
    /// the checkpoint's row count, and both end-use maps carry exactly this
    /// run's keys. Any mismatch is a typed refusal, so a caller can gate a
    /// restore on it and leave the calculator untouched.
    ///
    /// # Errors
    ///
    /// [`MetricsError::Snapshot`] naming the first section that differs.
    pub fn validate_snapshot(&self, snapshot: &MetricsSnapshot) -> Result<(), MetricsError> {
        if snapshot.plan != self.plan.snapshot() {
            return Err(MetricsError::Snapshot(
                "the checkpoint's metrics input plan does not match this run's \
                 resolved producer slots or setpoint deadband"
                    .to_string(),
            ));
        }
        if snapshot.time_res_secs != self.time_res_secs {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's metrics were written at time resolution {} s, \
                 this run's is {} s",
                snapshot.time_res_secs, self.time_res_secs
            )));
        }
        snapshot.validate_finite()?;
        let restored = &snapshot.accumulators;
        if restored.zone_accumulators.len() != self.zone_accumulators.len() {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's zone accumulators hold {} entries, this run's plan has {} zone inputs",
                restored.zone_accumulators.len(),
                self.zone_accumulators.len()
            )));
        }
        for (i, zone) in restored.zone_accumulators.iter().enumerate() {
            let expected_key = &self.plan.zone_inputs[i].zone_key;
            if zone.zone_key != *expected_key {
                return Err(MetricsError::Snapshot(format!(
                    "zone_accumulators[{i}] names zone '{}', expected '{expected_key}'",
                    zone.zone_key
                )));
            }
            if zone.temp_count > restored.total_row_count {
                return Err(MetricsError::Snapshot(format!(
                    "zone_accumulators[{i}] temp_count {} exceeds total row count {}",
                    zone.temp_count, restored.total_row_count
                )));
            }
            let configured_steps = zone.comfort_step_count + zone.unmet_step_count;
            if zone.comfort_step_count < 0.0
                || zone.unmet_step_count < 0.0
                || zone.unmet_heating_step_count < 0.0
                || zone.unmet_cooling_step_count < 0.0
                || configured_steps > restored.total_row_count as f64
            {
                return Err(MetricsError::Snapshot(format!(
                    "zone_accumulators[{i}] step counts do not fit {} rows",
                    restored.total_row_count
                )));
            }
            if zone.unmet_heating_step_count > zone.unmet_step_count
                || zone.unmet_cooling_step_count > zone.unmet_step_count
            {
                return Err(MetricsError::Snapshot(format!(
                    "zone_accumulators[{i}] unmet heating/cooling counts exceed the zone's unmet total"
                )));
            }
        }
        let ring_len = self.rolling_peak.buffer.len();
        if restored.rolling_peak.buffer.len() != ring_len {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's rolling peak ring holds {} readings, \
                 this run's time resolution needs {ring_len}",
                restored.rolling_peak.buffer.len()
            )));
        }
        // A ring position or count outside the ring (or above the rows fed)
        // is corrupted state: the restore's clamp would otherwise fold it
        // into a plausible-looking ring, silently scoring the resumed run's
        // peaks from a mixed ring.
        if restored.rolling_peak.head >= ring_len
            || restored.rolling_peak.count > ring_len
            || restored.rolling_peak.count as u64 > restored.total_row_count
        {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's rolling peak ring is inconsistent: head {} \
                 and count {} do not fit {ring_len} readings over {} rows",
                restored.rolling_peak.head, restored.rolling_peak.count, restored.total_row_count
            )));
        }
        // Active-step counters cannot exceed the rows that produced them:
        // a corrupted section could otherwise report a runtime fraction
        // above 1.0 for the resumed run.
        if restored.hvac_heating_active_steps > restored.total_row_count
            || restored.hvac_cooling_active_steps > restored.total_row_count
        {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's HVAC active-step counts (heating {}, cooling {}) \
                 exceed its {} rows",
                restored.hvac_heating_active_steps,
                restored.hvac_cooling_active_steps,
                restored.total_row_count
            )));
        }
        // Partial-setpoint and comfort/unmet step counters are incremented at
        // most once per row (and comfort/unmet are mutually exclusive): a
        // corrupted section could otherwise report a partial-setpoint fraction
        // above 1.0 or comfort/unmet hours exceeding the run's duration.
        if restored.setpoint_partial_row_count > restored.total_row_count {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's partial-setpoint row count ({}) exceeds its {} rows",
                restored.setpoint_partial_row_count, restored.total_row_count
            )));
        }
        if !restored.comfort_step_count.is_finite()
            || !restored.unmet_step_count.is_finite()
            || restored.comfort_step_count < 0.0
            || restored.unmet_step_count < 0.0
            || restored.comfort_step_count + restored.unmet_step_count
                > restored.total_row_count as f64
        {
            return Err(MetricsError::Snapshot(format!(
                "the checkpoint's setpoint step counts (comfort {}, unmet {}) \
                 do not fit its {} rows",
                restored.comfort_step_count, restored.unmet_step_count, restored.total_row_count
            )));
        }
        // The ordered keys of both maps must be this run's canonical keys:
        // a section whose maps lost or gained an end use would fold a
        // different run's columns into the resumed totals.
        if !restored
            .energy_by_end_use
            .keys()
            .eq(self.end_use_keys.iter())
        {
            return Err(MetricsError::Snapshot(
                "the checkpoint's energy by end use keys do not match this run's".to_string(),
            ));
        }
        if !restored.peak_by_end_use.keys().eq(self.end_use_keys.iter()) {
            return Err(MetricsError::Snapshot(
                "the checkpoint's peak by end use keys do not match this run's".to_string(),
            ));
        }
        Ok(())
    }

    /// Restores the accumulator's mutable state from its checkpoint
    /// section: the calculator keeps its own plan, config and time
    /// resolution, and the checkpoint's plan must resolve
    /// exactly the same slots; a mismatch means the checkpoint was fed
    /// from a different producer surface, and the refusal names it.
    ///
    /// # Errors
    ///
    /// [`MetricsError::Snapshot`] when the checkpoint's metrics section
    /// does not fit this calculator ([`Self::validate_snapshot`]).
    pub fn apply_snapshot(&mut self, snapshot: &MetricsSnapshot) -> Result<(), MetricsError> {
        // The whole section validates before anything changes, so a refused
        // restore leaves every accumulator as it was.
        self.validate_snapshot(snapshot)?;
        let restored = &snapshot.accumulators;
        // The rolling peak's ring is the backstop behind the resolution
        // gate above: a section whose ring this resolution cannot produce
        // refuses before anything changes, so the accumulators below take
        // the checkpoint's state only once the whole section is known to
        // fit.
        self.rolling_peak.restore(restored.rolling_peak.clone())?;
        self.total_electric_energy_j = restored.total_electric_energy_j;
        self.total_gas_energy_j = restored.total_gas_energy_j;
        self.total_consumption_j = restored.total_consumption_j;
        self.total_pv_generation_j_abs = restored.total_pv_generation_j_abs;
        self.peak_import_w = restored.peak_import_w;
        self.peak_export_w = restored.peak_export_w;
        // validate_snapshot pinned both maps' ordered keys to end_use_keys,
        // so their values align with the canonical dense slots.
        self.energy_by_end_use_j = restored.energy_by_end_use.values().copied().collect();
        self.peak_by_end_use_w = restored
            .peak_by_end_use
            .values()
            .map(|peak| peak_non_finite_or(*peak))
            .collect();
        self.comfort_step_count = restored.comfort_step_count;
        self.unmet_step_count = restored.unmet_step_count;
        self.envelope_window_solar_j = restored.envelope_window_solar_j;
        self.envelope_opaque_conduction_j = restored.envelope_opaque_conduction_j;
        self.envelope_window_conduction_j = restored.envelope_window_conduction_j;
        self.envelope_internal_mass_j = restored.envelope_internal_mass_j;
        self.envelope_interior_lwr_j = restored.envelope_interior_lwr_j;
        self.envelope_infiltration_j = restored.envelope_infiltration_j;
        self.envelope_ventilation_j = restored.envelope_ventilation_j;
        self.envelope_hvac_heating_j = restored.envelope_hvac_heating_j;
        self.envelope_hvac_cooling_j = restored.envelope_hvac_cooling_j;
        self.envelope_internal_gains_j = restored.envelope_internal_gains_j;
        self.envelope_duct_loss_j = restored.envelope_duct_loss_j;
        self.hvac_heating_electric_j = restored.hvac_heating_electric_j;
        self.hvac_cooling_electric_j = restored.hvac_cooling_electric_j;
        self.hvac_heating_active_steps = restored.hvac_heating_active_steps;
        self.hvac_cooling_active_steps = restored.hvac_cooling_active_steps;
        self.battery_energy_in_j = restored.battery_energy_in_j;
        self.battery_energy_out_j = restored.battery_energy_out_j;
        self.total_row_count = restored.total_row_count;
        self.setpoint_partial_row_count = restored.setpoint_partial_row_count;
        self.saw_setpoint_value = restored.saw_setpoint_value;
        self.nan_step_count = restored.nan_step_count;
        self.zone_accumulators
            .clone_from(&restored.zone_accumulators);
        Ok(())
    }

    /// Builds a validated replacement calculator from a checkpoint
    /// section, leaving this calculator untouched: the clone takes the
    /// snapshot's accumulators only after the whole section validates
    /// against this calculator's plan, so a refused restore discards the
    /// clone and the live calculator is unchanged. The counterpart of
    /// [`Self::apply_snapshot`] for a two-phase restore that stages the
    /// replacement before committing it.
    ///
    /// # Errors
    ///
    /// [`MetricsError::Snapshot`] when [`Self::validate_snapshot`] refuses
    /// the section.
    pub fn restored(&self, snapshot: &MetricsSnapshot) -> Result<Self, MetricsError> {
        let mut restored = self.clone();
        restored.apply_snapshot(snapshot)?;
        Ok(restored)
    }

    /// The plan this calculator is accumulating against.
    #[must_use]
    pub fn plan(&self) -> &MetricsInputPlan {
        &self.plan
    }

    /// Evolves this calculator onto a rebuilt input plan against an extended
    /// producer surface, leaving the source calculator untouched: the clone
    /// carries the new plan only once the plan proves compatible. Every
    /// scalar, envelope, comfort, HVAC COP, battery, rolling-peak and
    /// row-count accumulator is preserved bitwise; the per-end-use energy and
    /// peak accumulators are remapped by end-use key, so a newly introduced
    /// end use starts clean and an end use whose equipment left the roster
    /// keeps its prior total even when the evolved plan no longer binds a
    /// column for it.
    ///
    /// # Errors
    ///
    /// [`MetricsError::IncompatiblePlan`] when the evolved plan moves or
    /// drops a slot the live accumulators were fed from (the extended
    /// surface may add previously unresolved columns, never re-address an
    /// existing one).
    pub fn evolve_plan(&self, plan: MetricsInputPlan) -> Result<Self, MetricsError> {
        self.plan.validate_evolution_to(&plan)?;
        let (plan_keys, _) = plan.end_use_slots();
        let old_index: BTreeMap<&str, usize> = self
            .end_use_keys
            .iter()
            .enumerate()
            .map(|(index, key)| (key.as_str(), index))
            .collect();
        let mut keys = plan_keys;
        for key in &self.end_use_keys {
            if !keys.iter().any(|candidate| candidate == key) {
                keys.push(key.clone());
            }
        }
        keys.sort();
        let end_use_bindings = plan
            .end_use_columns
            .iter()
            .map(|(key, slot)| {
                let index = keys
                    .binary_search(key)
                    .expect("the key is in the canonical set collected above");
                (*slot, index)
            })
            .collect();
        let energy_by_end_use_j = keys
            .iter()
            .map(|key| {
                old_index
                    .get(key.as_str())
                    .map_or(0.0, |&index| self.energy_by_end_use_j[index])
            })
            .collect();
        let peak_by_end_use_w = keys
            .iter()
            .map(|key| {
                old_index
                    .get(key.as_str())
                    .map_or(f64::NEG_INFINITY, |&index| self.peak_by_end_use_w[index])
            })
            .collect();
        let has_envelope_columns = plan.has_envelope_columns();
        let mut evolved = self.clone();
        evolved.plan = plan;
        evolved.end_use_keys = keys;
        evolved.energy_by_end_use_j = energy_by_end_use_j;
        evolved.peak_by_end_use_w = peak_by_end_use_w;
        evolved.end_use_bindings = end_use_bindings;
        evolved.has_envelope_columns = has_envelope_columns;
        Ok(evolved)
    }

    /// Read the total electric power slot's value from the row view,
    /// returning `Some` for finite values and `None` for missing (null) or
    /// non-finite (NaN/Inf) values, incrementing
    /// [`nan_step_count`](Self::nan_step_count) on each skip. Total electric
    /// power is non-nullable in the catalogue, so an unwritten or null cell
    /// omits timestep energy and degrades reliability just as a written NaN
    /// does.
    fn guarded_power_value(&mut self, values: &RowView<'_>) -> Option<f64> {
        match values.slot(self.plan.total_electric_power_slot) {
            SlotValue::Finite(value) => Some(value),
            SlotValue::NonFinite | SlotValue::Null => {
                self.nan_step_count += 1;
                None
            }
        }
    }

    /// Update metrics from one step's producer row, treating every slot as
    /// written: the compatibility feed for callers that carry no validity
    /// mask. A NaN or infinity is still a non-finite reading.
    ///
    /// # Errors
    /// A non-finite accumulator after the row is a typed error in every
    /// build profile: a NaN power value contaminated the totals.
    pub fn accumulate_row(&mut self, row: &[f64]) -> Result<(), MetricsError> {
        self.accumulate(&RowView {
            row,
            validity: None,
        })
    }

    /// Update metrics from one step's producer row and its packed validity
    /// words, one bit per slot: an unwritten slot reads as null, distinct
    /// from a written non-finite value. The run feed's entry (the row
    /// plan's writer hands both over); the table feed builds the same
    /// words from Arrow nullability.
    ///
    /// # Errors
    /// The same errors [`Self::accumulate_row`] documents.
    pub fn accumulate_row_with_validity(
        &mut self,
        row: &[f64],
        validity_words: &[u64],
    ) -> Result<(), MetricsError> {
        self.accumulate(&RowView {
            row,
            validity: Some(validity_words),
        })
    }

    /// Update metrics from one step's row view.
    ///
    /// # Errors
    /// A non-finite accumulator after the row is a typed error in every
    /// build profile: a NaN power value contaminated the totals.
    fn accumulate(&mut self, values: &RowView<'_>) -> Result<(), MetricsError> {
        self.total_row_count += 1;
        let mut partial_row = false;

        // The row plan's producer slots hold the reporting unit of their
        // column; each read converts to SI once here (the run feed's
        // counterpart of the table feed's to_si), and the accumulators
        // hold J and W.
        //
        // Gross PV generation this step (the PV column is negative when
        // generating). Read once per row: it feeds both the gross
        // generation accumulator and the load-behind-the-meter figure.
        let pv_gen_w = self
            .plan
            .pv_power_slot
            .and_then(|slot| values.finite(slot))
            .map(|v| Unit::Kilowatt.to_si(v))
            .filter(|pv| *pv < 0.0)
            .map_or(0.0, f64::abs);

        if let Some(total_w) = self
            .guarded_power_value(values)
            .map(|v| Unit::Kilowatt.to_si(v))
        {
            self.total_electric_energy_j += total_w * self.timestep_s;
            // Gross consumption is the load behind the meter: the net
            // total plus self-consumed PV generation. Without this, an
            // always-exporting PV home reports 0 consumption even while
            // its loads run on self-consumed solar.
            let load_w = total_w + pv_gen_w;
            if load_w > 0.0 {
                self.total_consumption_j += load_w * self.timestep_s;
            }
            // Gross PV generation accumulates on the same row
            // eligibility as net and gross consumption (finite meter
            // total): a non-finite total row is a sensor dropout the
            // calculator explicitly skips, and counting PV on it while
            // the other two skip breaks the documented identity
            // net == gross_consumption − gross_pv and skews
            // renewable_energy_fraction.
            if pv_gen_w > 0.0 {
                self.total_pv_generation_j_abs += pv_gen_w * self.timestep_s;
            }
        }

        if let Some(gas_w) = self
            .plan
            .total_gas_power_slot
            .and_then(|slot| values.finite(slot))
            .map(|v| Unit::ThermPerHour.to_si(v))
        {
            self.total_gas_energy_j += gas_w * self.timestep_s;
        }

        if let Some(grid_w) = values
            .finite(self.plan.grid_power_slot)
            .map(|v| Unit::Kilowatt.to_si(v))
        {
            if grid_w > self.peak_import_w {
                self.peak_import_w = grid_w;
            }
            let export_w = (-grid_w).max(0.0);
            if export_w > self.peak_export_w {
                self.peak_export_w = export_w;
            }
            self.rolling_peak.push(grid_w);
        }

        for &(slot, index) in &self.end_use_bindings {
            match values.slot(slot) {
                SlotValue::Finite(value_kw) => {
                    let value_w = Unit::Kilowatt.to_si(value_kw);
                    self.energy_by_end_use_j[index] += value_w * self.timestep_s;
                    if value_w > self.peak_by_end_use_w[index] {
                        self.peak_by_end_use_w[index] = value_w;
                    }
                }
                SlotValue::NonFinite | SlotValue::Null => self.nan_step_count += 1,
            }
        }

        if self.plan.zone_inputs.is_empty()
            && let Some(inputs) = &self.plan.setpoints
        {
            let heating_runtime = read_axis_slot(values, inputs.heating.runtime_slot);
            let heating_scheduled = read_axis_slot(values, inputs.heating.scheduled_slot);
            let cooling_runtime = read_axis_slot(values, inputs.cooling.runtime_slot);
            let cooling_scheduled = read_axis_slot(values, inputs.cooling.scheduled_slot);
            self.saw_setpoint_value |= is_finite_slot(heating_runtime)
                || is_finite_slot(heating_scheduled)
                || is_finite_slot(cooling_runtime)
                || is_finite_slot(cooling_scheduled);

            let (heating_c, heating_partial) = effective_axis_setpoint(
                heating_runtime,
                heating_scheduled,
                HEATING_DISABLED_SETPOINT_C,
            );
            let (cooling_c, cooling_partial) = effective_axis_setpoint(
                cooling_runtime,
                cooling_scheduled,
                COOLING_DISABLED_SETPOINT_C,
            );
            partial_row |= heating_partial || cooling_partial;

            if let SlotValue::Finite(indoor_c) = values.slot(inputs.zone_temperature_slot) {
                let evaluation =
                    evaluate_setpoint_band(indoor_c, inputs.deadband_c, heating_c, cooling_c);
                if evaluation.unmet_load_c.is_some() {
                    if evaluation.is_comfortable {
                        self.comfort_step_count += 1.0;
                    } else {
                        self.unmet_step_count += 1.0;
                    }
                }
            }
        }

        // Per-zone metrics accumulation on multi-zone plans.
        for (zone, accumulator) in self
            .plan
            .zone_inputs
            .iter()
            .zip(self.zone_accumulators.iter_mut())
        {
            if let SlotValue::Finite(temp_c) = values.slot(zone.temperature_slot) {
                accumulator.sum_temp_c += temp_c;
                accumulator.temp_count += 1;
                accumulator.min_temp_c = Some(
                    accumulator
                        .min_temp_c
                        .map_or(temp_c, |current| current.min(temp_c)),
                );
                accumulator.max_temp_c = Some(
                    accumulator
                        .max_temp_c
                        .map_or(temp_c, |current| current.max(temp_c)),
                );
            }
            if zone.is_conditioned && zone_has_setpoint_columns(zone) {
                let heating_runtime = read_axis_slot(values, zone.heating.runtime_slot);
                let heating_scheduled = read_axis_slot(values, zone.heating.scheduled_slot);
                let cooling_runtime = read_axis_slot(values, zone.cooling.runtime_slot);
                let cooling_scheduled = read_axis_slot(values, zone.cooling.scheduled_slot);
                accumulator.saw_setpoint_value |= is_finite_slot(heating_runtime)
                    || is_finite_slot(heating_scheduled)
                    || is_finite_slot(cooling_runtime)
                    || is_finite_slot(cooling_scheduled);
                let (heating_c, heating_partial) = effective_axis_setpoint(
                    heating_runtime,
                    heating_scheduled,
                    HEATING_DISABLED_SETPOINT_C,
                );
                let (cooling_c, cooling_partial) = effective_axis_setpoint(
                    cooling_runtime,
                    cooling_scheduled,
                    COOLING_DISABLED_SETPOINT_C,
                );
                partial_row |= heating_partial || cooling_partial;
                if let SlotValue::Finite(temp_c) = values.slot(zone.temperature_slot) {
                    let evaluation =
                        evaluate_setpoint_band(temp_c, zone.deadband_c, heating_c, cooling_c);
                    if evaluation.unmet_load_c.is_some() {
                        if evaluation.is_comfortable {
                            accumulator.comfort_step_count += 1.0;
                        } else {
                            accumulator.unmet_step_count += 1.0;
                            let half_band = zone.deadband_c / 2.0;
                            if heating_c.is_some_and(|heating| temp_c < heating - half_band) {
                                accumulator.unmet_heating_step_count += 1.0;
                            }
                            if cooling_c.is_some_and(|cooling| temp_c > cooling + half_band) {
                                accumulator.unmet_cooling_step_count += 1.0;
                            }
                        }
                    }
                }
            }
            let dt = self.timestep_s;
            let accumulate_slot = |slot: Option<usize>, target: &mut f64| {
                if let Some(slot) = slot
                    && let Some(value) = values.finite(slot)
                {
                    *target += value * dt;
                }
            };
            let envelope = zone.envelope;
            accumulate_slot(
                envelope.window_solar,
                &mut accumulator.envelope_window_solar_j,
            );
            accumulate_slot(envelope.wall, &mut accumulator.envelope_wall_j);
            accumulate_slot(envelope.floor, &mut accumulator.envelope_floor_j);
            accumulate_slot(envelope.roof, &mut accumulator.envelope_roof_j);
            accumulate_slot(envelope.window, &mut accumulator.envelope_window_j);
            accumulate_slot(
                envelope.internal_mass,
                &mut accumulator.envelope_internal_mass_j,
            );
            accumulate_slot(
                envelope.infiltration,
                &mut accumulator.envelope_infiltration_j,
            );
            accumulate_slot(
                envelope.forced_ventilation,
                &mut accumulator.envelope_ventilation_j,
            );
            accumulate_slot(
                envelope.natural_ventilation,
                &mut accumulator.envelope_ventilation_j,
            );
            accumulate_slot(
                envelope.interior_lwr,
                &mut accumulator.envelope_interior_lwr_j,
            );
            accumulate_slot(
                envelope.internal_gains,
                &mut accumulator.envelope_internal_gains_j,
            );
            accumulate_slot(
                envelope.hvac_heating,
                &mut accumulator.envelope_hvac_heating_j,
            );
            accumulate_slot(
                envelope.hvac_cooling,
                &mut accumulator.envelope_hvac_cooling_j,
            );
            accumulate_slot(
                envelope.interzone_partition,
                &mut accumulator.envelope_interzone_partition_j,
            );
            accumulate_slot(
                envelope.interzone_sensible,
                &mut accumulator.envelope_interzone_sensible_j,
            );
            if zone.multi_head {
                accumulate_slot(
                    zone.multi_head_hvac_electric,
                    &mut accumulator.hvac_electric_j,
                );
                accumulate_slot(
                    zone.multi_head_unmet_heating,
                    &mut accumulator.unmet_heating_j,
                );
                accumulate_slot(
                    zone.multi_head_unmet_cooling,
                    &mut accumulator.unmet_cooling_j,
                );
            }
        }
        if partial_row {
            self.setpoint_partial_row_count += 1;
        }

        // Envelope component loads [W → J over the step].
        if let Some(slot) = self.plan.window_solar_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_window_solar_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.infiltration_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_infiltration_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.interior_lwr_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_interior_lwr_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.internal_gains_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_internal_gains_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.opaque_conduction_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_opaque_conduction_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.window_conduction_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_window_conduction_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.internal_mass_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_internal_mass_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.forced_ventilation_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_ventilation_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.natural_ventilation_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_ventilation_j += v * self.timestep_s;
        }
        if let Some(slot) = self.plan.duct_loss_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_duct_loss_j += v * self.timestep_s;
        }

        // HVAC thermal delivered accumulation for COP and envelope loads.
        // A finite reading above the noise floor is an active step for that
        // side; null and non-finite cells neither accumulate nor count.
        if let Some(slot) = self.plan.hvac_heating_delivered_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_hvac_heating_j += v * self.timestep_s;
            if v > EPSILON {
                self.hvac_heating_active_steps += 1;
            }
        }
        if let Some(slot) = self.plan.hvac_cooling_delivered_w_slot
            && let Some(v) = values.finite(slot)
        {
            self.envelope_hvac_cooling_j += v * self.timestep_s;
            if v.abs() > EPSILON {
                self.hvac_cooling_active_steps += 1;
            }
        }

        // HVAC electric power accumulation for COP.
        if let Some(slot) = self.plan.hvac_heating_kw_slot
            && let Some(w) = values.finite(slot).map(|v| Unit::Kilowatt.to_si(v))
            && w > 0.0
        {
            self.hvac_heating_electric_j += w * self.timestep_s;
        }
        if let Some(slot) = self.plan.hvac_cooling_kw_slot
            && let Some(w) = values.finite(slot).map(|v| Unit::Kilowatt.to_si(v))
            && w > 0.0
        {
            self.hvac_cooling_electric_j += w * self.timestep_s;
        }

        // Battery energy tracking for round-trip efficiency.
        if let Some(slot) = self.plan.battery_kw_slot
            && let Some(w) = values.finite(slot).map(|v| Unit::Kilowatt.to_si(v))
        {
            if w > 0.0 {
                self.battery_energy_in_j += w * self.timestep_s;
            } else if w < 0.0 {
                self.battery_energy_out_j += w.abs() * self.timestep_s;
            }
        }

        // A NaN in any accumulator means a NaN power value contaminated the
        // totals: a typed error in every build profile.
        if self.total_electric_energy_j.is_nan() {
            return Err(MetricsError::NonFiniteAccumulator(
                "total_electric_energy_j".to_string(),
            ));
        }
        if self.total_consumption_j.is_nan() {
            return Err(MetricsError::NonFiniteAccumulator(
                "total_consumption_j".to_string(),
            ));
        }
        if self.total_gas_energy_j.is_nan() {
            return Err(MetricsError::NonFiniteAccumulator(
                "total_gas_energy_j".to_string(),
            ));
        }
        if self.has_envelope_columns {
            if self.envelope_hvac_heating_j.is_nan() {
                return Err(MetricsError::NonFiniteAccumulator(
                    "envelope_hvac_heating_j".to_string(),
                ));
            }
            if self.envelope_hvac_cooling_j.is_nan() {
                return Err(MetricsError::NonFiniteAccumulator(
                    "envelope_hvac_cooling_j".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Finalize and return all derived metrics.
    ///
    /// # Errors
    /// A non-finite accumulator or peak at finish time is a typed error in
    /// every build profile: NaN/Inf propagation early prevents downstream
    /// corruption of visualisation and RL environment observation pipelines.
    pub fn finish(self) -> Result<FullSimulationMetrics, MetricsError> {
        #[cfg(feature = "observe")]
        self.log_end_use_diagnostics();
        tracing::debug!(
            end_uses = self.end_use_keys.len(),
            gas = self.plan.total_gas_power_slot.is_some(),
            pv = self.plan.pv_power_slot.is_some(),
            setpoints = self.plan.setpoints.is_some(),
            envelope_loads = self.has_envelope_columns,
            hvac_power = self.plan.hvac_heating_kw_slot.is_some()
                || self.plan.hvac_cooling_kw_slot.is_some(),
            battery = self.plan.battery_kw_slot.is_some(),
            "metric groups computed at finish"
        );
        // Each end use's peak is held in SI watts (the accumulator's and
        // the checkpoint section's unit) and converts once to kW here, the
        // reporting boundary the kW-named field contracts to. The
        // NEG_INFINITY sentinel an end use holds before its first finite
        // reading finalizes as 0.0; finite peaks pass through unclamped, so
        // an all-negative series (PV generation) keeps its signed peak and
        // a signed zero stays signed.
        let peak_by_end_use_kw: BTreeMap<String, f64> = self
            .end_use_keys
            .iter()
            .cloned()
            .zip(self.peak_by_end_use_w.iter().map(|peak_w| {
                if *peak_w == f64::NEG_INFINITY {
                    0.0
                } else {
                    Unit::Kilowatt.from_si(*peak_w)
                }
            }))
            .collect();

        let renewable_energy_fraction = self.plan.pv_power_slot.map(|_| {
            if self.total_consumption_j <= 0.0 {
                0.0
            } else {
                // Fraction of the gross load covered by PV. Not clamped: a
                // net-positive home legitimately covers more than 100 % of
                // its load, and clamping would report exactly that as 1.0.
                self.total_pv_generation_j_abs / self.total_consumption_j
            }
        });

        let has_scored_setpoint_surface = if self.plan.zone_inputs.is_empty() {
            self.plan.setpoints.is_some()
        } else {
            self.plan
                .zone_inputs
                .iter()
                .any(|zone| zone.is_conditioned && zone_has_setpoint_columns(zone))
        };
        let rows_with_partial_setpoint_data_fraction = has_scored_setpoint_surface.then(|| {
            if self.total_row_count > 0 {
                self.setpoint_partial_row_count as f64 / self.total_row_count as f64
            } else {
                0.0
            }
        });

        // Compute actual simulation duration and coverage.
        let actual_duration_h = self.total_row_count as f64 * self.timestep_h;

        // ASHRAE HoF 2021 Ch.15: standard (non-leap) year = 365 d = 8760 h;
        // leap year = 366 d = 8784 h. The calendar year is the run's start
        // time in-run, the table's first Time value for the table feed.
        let year = self.coverage_year;
        let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);

        // Coverage: determined by accumulated row-hours vs a full calendar year.
        let coverage = if actual_duration_h < 8759.0 {
            SimulationCoverage::PartialYear
        } else if actual_duration_h > 8784.0 {
            SimulationCoverage::MultiYear
        } else if is_leap && actual_duration_h >= 8759.0 {
            SimulationCoverage::LeapYear
        } else {
            SimulationCoverage::FullYear
        };

        // The result already carries the accumulated duration and its
        // coverage (`simulation_duration_hours`, `coverage`): a run that
        // finished before its configured end legitimately has fewer rows
        // (a stepped run stopped early, a skipped Feb 29), so no
        // row-hours-versus-config.duration check fires here.

        // Warn on non-full-year simulations.
        match coverage {
            SimulationCoverage::PartialYear => {
                tracing::warn!(
                    actual_duration_h = actual_duration_h,
                    "simulation covers a partial year; energy totals do not represent a full calendar year"
                );
            }
            SimulationCoverage::MultiYear => {
                tracing::warn!(
                    actual_duration_h = actual_duration_h,
                    "simulation covers multiple years; energy totals aggregate more than one calendar year"
                );
            }
            SimulationCoverage::FullYear | SimulationCoverage::LeapYear => {}
        }

        // Invariant: no accumulator may contain NaN or Inf at finish time.
        // Catching NaN/Inf propagation early prevents downstream corruption
        // of visualisation and RL environment observation pipelines: a typed
        // error in every build profile.
        if self.total_electric_energy_j.is_nan() || !self.total_electric_energy_j.is_finite() {
            return Err(MetricsError::NonFiniteAccumulator(
                "total_electric_energy_j".to_string(),
            ));
        }
        if self.total_consumption_j.is_nan() || !self.total_consumption_j.is_finite() {
            return Err(MetricsError::NonFiniteAccumulator(
                "total_consumption_j".to_string(),
            ));
        }
        if self.total_gas_energy_j.is_nan() || !self.total_gas_energy_j.is_finite() {
            return Err(MetricsError::NonFiniteAccumulator(
                "total_gas_energy_j".to_string(),
            ));
        }
        if self.peak_import_w.is_nan() || !self.peak_import_w.is_finite() {
            return Err(MetricsError::NonFiniteAccumulator(
                "peak_import_w".to_string(),
            ));
        }
        if self.peak_export_w.is_nan() || !self.peak_export_w.is_finite() {
            return Err(MetricsError::NonFiniteAccumulator(
                "peak_export_w".to_string(),
            ));
        }
        if self.has_envelope_columns {
            if self.envelope_hvac_heating_j.is_nan() || !self.envelope_hvac_heating_j.is_finite() {
                return Err(MetricsError::NonFiniteAccumulator(
                    "envelope_hvac_heating_j".to_string(),
                ));
            }
            if self.envelope_hvac_cooling_j.is_nan() || !self.envelope_hvac_cooling_j.is_finite() {
                return Err(MetricsError::NonFiniteAccumulator(
                    "envelope_hvac_cooling_j".to_string(),
                ));
            }
        }

        // Normalize leap-year totals to standard 8760 h year
        // (ASHRAE HoF 2021 Ch.15). Applies to both electric and gas
        // energy so that the combined total is on a consistent time base.
        let leap_factor = if coverage == SimulationCoverage::LeapYear {
            HOURS_PER_YEAR / actual_duration_h
        } else {
            1.0
        };
        let total_electric_energy_j = self.total_electric_energy_j * leap_factor;
        let total_consumption_j = self.total_consumption_j * leap_factor;
        let total_pv_generation_j = self.total_pv_generation_j_abs * leap_factor;
        let energy_by_end_use_j: BTreeMap<String, f64> = self
            .end_use_keys
            .iter()
            .cloned()
            .zip(
                self.energy_by_end_use_j
                    .iter()
                    .map(|energy_j| energy_j * leap_factor),
            )
            .collect();

        let gas_energy = self.plan.total_gas_power_slot.map(|_| {
            // The record keeps its therms/kWh reporting units, each
            // converted once from the calculator's joule total.
            let gas_j = self.total_gas_energy_j * leap_factor;
            let therms = Energy::new::<joule_marker>(gas_j).get::<therm_marker>();
            let kwh = Energy::new::<joule_marker>(gas_j).get::<kilowatt_hour_marker>();
            GasEnergyMetrics {
                total_therms: therms,
                total_kwh_equivalent: kwh,
            }
        });

        let nan_step_count = self.nan_step_count;
        let metrics_reliability = if nan_step_count > 0 {
            Reliability::Degraded
        } else {
            Reliability::Reliable
        };

        #[cfg(feature = "observe")]
        if nan_step_count > 0 {
            tracing::warn!(
                nan_step_count,
                "missing or non-finite power values were detected and skipped during metric \
                 accumulation; check source simulation output for null or NaN/Inf telemetry"
            );
        }

        // Seasonal efficiency: runtime fractions report how much of the run
        // each HVAC side was active, and the guarded COP is reported only
        // when the side operated and clears both guard thresholds. A
        // standby-dominated season reports `None`, never a misleading zero
        // or sub-1.0 value.
        let hvac_heating_runtime_fraction = hvac_runtime_fraction(
            self.plan.hvac_heating_delivered_w_slot,
            self.plan.hvac_heating_kw_slot,
            self.hvac_heating_active_steps,
            self.total_row_count,
        );
        let hvac_cooling_runtime_fraction = hvac_runtime_fraction(
            self.plan.hvac_cooling_delivered_w_slot,
            self.plan.hvac_cooling_kw_slot,
            self.hvac_cooling_active_steps,
            self.total_row_count,
        );
        let hvac_heating_cop = guarded_cop(
            hvac_heating_runtime_fraction,
            self.hvac_heating_active_steps,
            self.envelope_hvac_heating_j.max(0.0),
            self.hvac_heating_electric_j,
            self.cop_guards,
        );
        let hvac_cooling_cop = guarded_cop(
            hvac_cooling_runtime_fraction,
            self.hvac_cooling_active_steps,
            self.envelope_hvac_cooling_j.abs(),
            self.hvac_cooling_electric_j,
            self.cop_guards,
        );
        let hvac_cooling_seasonal_eer = hvac_cooling_cop.map(|cop| cop * BTU_PER_HR_PER_W);

        // Per-zone metrics for multi-zone plans. Single-zone plans carry no
        // zone inputs, leaving the legacy map empty and the legacy comfort
        // and unmet fields untouched.
        let mut zone_metrics: BTreeMap<String, ZoneMetrics> = BTreeMap::new();
        let mut worst_zone_unmet_load_hours: Option<f64> = None;
        let mut summary_comfort: Option<f64> = None;
        let mut summary_unmet: Option<f64> = None;
        if !self.plan.zone_inputs.is_empty() {
            let mut eligible_area = 0.0;
            let mut weighted_comfort = 0.0;
            let mut weighted_unmet = 0.0;
            let mut eligible_zones = 0usize;
            let mut worst: Option<f64> = None;
            for (zone, accumulator) in self.plan.zone_inputs.iter().zip(&self.zone_accumulators) {
                let (mean_temp_c, min_temp_c, max_temp_c) = if accumulator.temp_count > 0 {
                    let mean = accumulator.sum_temp_c / accumulator.temp_count as f64;
                    (
                        Some(mean),
                        Some(accumulator.min_temp_c.unwrap_or(mean)),
                        Some(accumulator.max_temp_c.unwrap_or(mean)),
                    )
                } else {
                    (None, None, None)
                };
                let score_comfort = zone.is_conditioned
                    && zone_has_setpoint_columns(zone)
                    && accumulator.saw_setpoint_value;
                let comfort_hours =
                    score_comfort.then_some(accumulator.comfort_step_count * self.timestep_h);
                let unmet_load_hours =
                    score_comfort.then_some(accumulator.unmet_step_count * self.timestep_h);
                let unmet_heating_hours =
                    score_comfort.then_some(accumulator.unmet_heating_step_count * self.timestep_h);
                let unmet_cooling_hours =
                    score_comfort.then_some(accumulator.unmet_cooling_step_count * self.timestep_h);
                let has_envelope_columns = [
                    zone.envelope.window_solar,
                    zone.envelope.wall,
                    zone.envelope.floor,
                    zone.envelope.roof,
                    zone.envelope.window,
                    zone.envelope.internal_mass,
                    zone.envelope.infiltration,
                    zone.envelope.forced_ventilation,
                    zone.envelope.natural_ventilation,
                    zone.envelope.interior_lwr,
                    zone.envelope.internal_gains,
                    zone.envelope.hvac_heating,
                    zone.envelope.hvac_cooling,
                    zone.envelope.interzone_partition,
                    zone.envelope.interzone_sensible,
                ]
                .iter()
                .any(Option::is_some);
                let kwh = |j: f64| Energy::new::<joule_marker>(j).get::<kilowatt_hour_marker>();
                let envelope_loads_kwh = has_envelope_columns.then(|| ZoneEnvelopeLoadsKwh {
                    window_solar_kwh: kwh(accumulator.envelope_window_solar_j),
                    window_conduction_kwh: kwh(accumulator.envelope_window_j),
                    opaque_conduction_kwh: kwh(accumulator.envelope_wall_j
                        + accumulator.envelope_floor_j
                        + accumulator.envelope_roof_j),
                    interior_lwr_kwh: kwh(accumulator.envelope_interior_lwr_j),
                    infiltration_kwh: kwh(accumulator.envelope_infiltration_j),
                    ventilation_kwh: kwh(accumulator.envelope_ventilation_j),
                    hvac_heating_kwh: kwh(accumulator.envelope_hvac_heating_j),
                    hvac_cooling_kwh: kwh(accumulator.envelope_hvac_cooling_j),
                    internal_gains_kwh: kwh(accumulator.envelope_internal_gains_j),
                    internal_mass_kwh: kwh(accumulator.envelope_internal_mass_j),
                    interzone_partition_kwh: kwh(accumulator.envelope_interzone_partition_j),
                    interzone_sensible_kwh: kwh(accumulator.envelope_interzone_sensible_j),
                });
                if zone.is_conditioned && comfort_hours.is_some() && unmet_load_hours.is_some() {
                    if !zone.floor_area_m2.is_finite() || zone.floor_area_m2 < 0.0 {
                        return Err(MetricsError::InvalidEligibleArea(format!(
                            "zone '{}' has invalid eligible floor area {}",
                            zone.zone_key, zone.floor_area_m2
                        )));
                    }
                    eligible_area += zone.floor_area_m2;
                    weighted_comfort += zone.floor_area_m2 * comfort_hours.unwrap_or(0.0);
                    weighted_unmet += zone.floor_area_m2 * unmet_load_hours.unwrap_or(0.0);
                    eligible_zones += 1;
                    let unmet = unmet_load_hours.unwrap_or(0.0);
                    worst = Some(worst.map_or(unmet, |current: f64| current.max(unmet)));
                }
                let (
                    hvac_electric_kwh,
                    hvac_heating_delivered_kwh,
                    hvac_cooling_delivered_kwh,
                    unmet_heating_kwh,
                    unmet_cooling_kwh,
                ) = if zone.multi_head {
                    (
                        Some(kwh(accumulator.hvac_electric_j)),
                        zone.envelope
                            .hvac_heating
                            .map(|_| kwh(accumulator.envelope_hvac_heating_j)),
                        zone.envelope
                            .hvac_cooling
                            .map(|_| kwh(accumulator.envelope_hvac_cooling_j)),
                        Some(kwh(accumulator.unmet_heating_j)),
                        Some(kwh(accumulator.unmet_cooling_j)),
                    )
                } else {
                    (None, None, None, None, None)
                };
                zone_metrics.insert(
                    zone.zone_key.clone(),
                    ZoneMetrics {
                        zone_key: zone.zone_key.clone(),
                        display_name: zone.display_name.clone(),
                        floor_area_m2: zone.floor_area_m2,
                        is_conditioned: zone.is_conditioned,
                        served_by_hvac: zone.served_by_hvac,
                        mean_temp_c,
                        min_temp_c,
                        max_temp_c,
                        comfort_hours,
                        unmet_load_hours,
                        unmet_heating_hours,
                        unmet_cooling_hours,
                        envelope_loads_kwh,
                        hvac_electric_kwh,
                        hvac_heating_delivered_kwh,
                        hvac_cooling_delivered_kwh,
                        unmet_heating_kwh,
                        unmet_cooling_kwh,
                    },
                );
            }
            if eligible_zones > 0 {
                if !eligible_area.is_finite() || eligible_area <= 0.0 {
                    return Err(MetricsError::InvalidEligibleArea(format!(
                        "total eligible conditioned floor area must be positive, got {eligible_area}"
                    )));
                }
                summary_comfort = Some(weighted_comfort / eligible_area);
                summary_unmet = Some(weighted_unmet / eligible_area);
                worst_zone_unmet_load_hours = worst;
            }
        }

        let final_comfort_hours = if self.plan.zone_inputs.is_empty() {
            self.setpoint_metric(self.comfort_step_count)
        } else {
            summary_comfort
        };
        let final_unmet_load_hours = if self.plan.zone_inputs.is_empty() {
            self.setpoint_metric(self.unmet_step_count)
        } else {
            summary_unmet
        };

        Ok(FullSimulationMetrics {
            metrics: SimulationMetrics {
                total_energy_kwh: TotalEnergyKwh {
                    net_energy_kwh: Energy::new::<joule_marker>(total_electric_energy_j)
                        .get::<kilowatt_hour_marker>(),
                    gross_consumption_kwh: Energy::new::<joule_marker>(total_consumption_j)
                        .get::<kilowatt_hour_marker>(),
                    gross_pv_generation_kwh: Energy::new::<joule_marker>(total_pv_generation_j)
                        .get::<kilowatt_hour_marker>(),
                    per_end_use: energy_by_end_use_j
                        .into_iter()
                        .map(|(k, v_j)| {
                            (
                                k,
                                Energy::new::<joule_marker>(v_j).get::<kilowatt_hour_marker>(),
                            )
                        })
                        .collect(),
                    duration_hours: actual_duration_h,
                },
                peak_power_kw: PeakPowerKw {
                    per_end_use: peak_by_end_use_kw,
                    rolling: self.rolling_peak.finish(),
                },
                comfort_hours: final_comfort_hours,
                unmet_load_hours: final_unmet_load_hours,
                renewable_energy_fraction,
                grid_interaction_metrics: GridInteractionMetrics {
                    peak_import_kw: Unit::Kilowatt.from_si(self.peak_import_w.max(0.0)),
                    peak_export_kw: Unit::Kilowatt.from_si(self.peak_export_w.max(0.0)),
                },
                envelope_loads_kwh: if self.has_envelope_columns {
                    Some(EnvelopeComponentLoadsKwh {
                        window_solar_kwh: Energy::new::<joule_marker>(self.envelope_window_solar_j)
                            .get::<kilowatt_hour_marker>(),
                        window_conduction_kwh: Energy::new::<joule_marker>(
                            self.envelope_window_conduction_j,
                        )
                        .get::<kilowatt_hour_marker>(),
                        opaque_conduction_kwh: Energy::new::<joule_marker>(
                            self.envelope_opaque_conduction_j,
                        )
                        .get::<kilowatt_hour_marker>(),
                        internal_mass_kwh: Energy::new::<joule_marker>(
                            self.envelope_internal_mass_j,
                        )
                        .get::<kilowatt_hour_marker>(),
                        interior_lwr_kwh: Energy::new::<joule_marker>(self.envelope_interior_lwr_j)
                            .get::<kilowatt_hour_marker>(),
                        infiltration_kwh: Energy::new::<joule_marker>(self.envelope_infiltration_j)
                            .get::<kilowatt_hour_marker>(),
                        ventilation_kwh: Energy::new::<joule_marker>(self.envelope_ventilation_j)
                            .get::<kilowatt_hour_marker>(),
                        hvac_heating_kwh: Energy::new::<joule_marker>(self.envelope_hvac_heating_j)
                            .get::<kilowatt_hour_marker>(),
                        hvac_cooling_kwh: Energy::new::<joule_marker>(self.envelope_hvac_cooling_j)
                            .get::<kilowatt_hour_marker>(),
                        internal_gains_kwh: Energy::new::<joule_marker>(
                            self.envelope_internal_gains_j,
                        )
                        .get::<kilowatt_hour_marker>(),
                        duct_loss_kwh: Energy::new::<joule_marker>(self.envelope_duct_loss_j)
                            .get::<kilowatt_hour_marker>(),
                    })
                } else {
                    None
                },
                efficiency: EfficiencyMetrics {
                    hvac_heating_cop,
                    hvac_cooling_cop,
                    hvac_cooling_seasonal_eer,
                    hvac_heating_runtime_fraction,
                    hvac_cooling_runtime_fraction,
                    water_heater_cop: None, // requires WH-specific telemetry columns
                    battery_round_trip_efficiency: if self.battery_energy_in_j > EPSILON {
                        Some(self.battery_energy_out_j / self.battery_energy_in_j)
                    } else {
                        None
                    },
                },
                rows_with_partial_setpoint_data_fraction,
                simulation_duration_hours: actual_duration_h,
                coverage,
                nan_step_count,
                metrics_reliability,
                zone_metrics,
                worst_zone_unmet_load_hours,
            },
            gas_energy,
        })
    }

    /// One end-use diagnostics log per run, at finish (the per-batch
    /// boundary log of the flushed-batch feed is gone with it).
    #[cfg(feature = "observe")]
    fn log_end_use_diagnostics(&self) {
        let mut parts: Vec<String> = Vec::new();
        for (key, val) in self.end_use_keys.iter().zip(&self.energy_by_end_use_j) {
            parts.push(format!("{key}={val:.3}J"));
        }
        for (key, count) in &self.plan.end_use_equipment_counts {
            parts.push(format!("n_{key}={count}"));
        }
        parts.push(format!(
            "hvac_heating_j={:.1}",
            self.hvac_heating_electric_j
        ));
        parts.push(format!(
            "hvac_cooling_j={:.1}",
            self.hvac_cooling_electric_j
        ));
        tracing::info!(
            end_use_diagnostics = %parts.join(", "),
            "end-use metrics at run finish"
        );
    }
}

/// One HVAC side's runtime fraction: active steps over the run's rows,
/// present only when the producer surface carries both the delivered and
/// the end-use electric column and the run has rows. A side with no plant
/// (`kw_slot` absent), a table without the delivered column, and a
/// zero-row run all report `None` rather than a zero that hides the
/// absence.
fn hvac_runtime_fraction(
    delivered_w_slot: Option<usize>,
    kw_slot: Option<usize>,
    active_steps: u64,
    total_row_count: u64,
) -> Option<f64> {
    (delivered_w_slot.is_some() && kw_slot.is_some() && total_row_count > 0)
        .then_some(active_steps as f64 / total_row_count as f64)
}

/// One HVAC side's guarded seasonal COP: `Some(delivered / electric)` only
/// when the side operated (`active_steps > 0` with a non-noise delivered
/// energy) and both the runtime-fraction and delivered-energy thresholds
/// pass. Any other case is `None`, never a standby-dominated value.
fn guarded_cop(
    runtime_fraction: Option<f64>,
    active_steps: u64,
    delivered_j: f64,
    electric_j: f64,
    guards: HvacCopGuards,
) -> Option<f64> {
    let runtime_fraction = runtime_fraction?;
    if active_steps == 0 || delivered_j <= EPSILON || electric_j <= EPSILON {
        return None;
    }
    if runtime_fraction < guards.min_runtime_fraction || delivered_j < guards.min_delivered_j {
        return None;
    }
    Some(delivered_j / electric_j)
}

/// Renders naive local wall-clock milliseconds as the wall clock they
/// carry: the reading the `Time` column's values name in errors.
fn naive_local_clock(local_ms: i64) -> String {
    DateTime::from_timestamp_millis(local_ms)
        .map(|instant| instant.naive_utc().to_string())
        .unwrap_or_else(|| format!("{local_ms} ms"))
}

/// Computes the run metrics from any results table: the same accumulator
/// the run feeds per step, fed from the table instead.
///
/// The table is a `Timestep` table: a `Time` column of naive local
/// wall-clock milliseconds and `Float64` columns, every consecutive pair
/// of `Time` values exactly `time_res` apart and no `Step Count` column.
/// A reduced table passed with the step resolution is an error naming the
/// first offending pair of `Time` values (or the `Step Count` column), so
/// an `Hourly` table passed with `time_res = 900` is an error, not wrong
/// metrics. The columns resolve through the catalogue: a column whose
/// Arrow type contradicts its declaration is an error naming it. An empty
/// table is an error naming it.
///
/// What the run's calculator reads from its stored config comes from the
/// table: the year of the first `Time` value decides the leap-year
/// coverage, the duration is the row count times `time_res`, and
/// `setpoint_deadband_c` is the config field's value. A metrics input
/// variable absent from the table leaves the metric it feeds `None`, by
/// the same rule as in-run (the total electric power column is required).
/// A table the run itself recorded therefore scores the run's metrics on
/// bits. The seasonal COP guard thresholds default to
/// [`HvacCopGuards::default`]; a caller overriding them uses
/// [`metrics_from_table_with_guards`]. Multi-zone tables also read the
/// catalogue's roster-frozen zone conditioning, floor-area, HVAC-service and
/// setpoint-axis metadata; a multi-zone catalogue without that metadata is refused rather
/// than silently scored through the legacy single-zone summary. Multi-zone
/// scoring also requires every modelled zone's `Temperature - {label} (C)`
/// column (emitted from verbosity 2) and, for each conditioned zone with a
/// declared setpoint axis, at least one scheduled or runtime setpoint column
/// for that axis (the per-zone setpoint columns are emitted from verbosity
/// 7); a missing required column returns
/// [`MetricsError::MissingRequiredColumn`] naming the zone, label, and
/// minimum verbosity. A verbosity-7 report carries every legacy required
/// column and scores bit-identically to the in-run metrics. Multi-head zones
/// also require an explicit named selection of their three per-zone
/// multi-head columns, whose verbosity-9 tier is outside every report preset.
///
/// # Errors
///
/// [`MetricsError::EmptyTable`] for a table with no rows;
/// [`MetricsError::NonTimestepTable`] for a `Step Count` column, a
/// missing `Time` column, a null `Time` value, a `Time` value outside
/// the calendar range, or a consecutive pair not exactly `time_res`
/// apart;
/// [`MetricsError::ColumnTypeMismatch`] for a column contradicting its
/// catalogue declaration; [`MetricsError::InconsistentBatches`] for
/// batches that do not share one schema;
/// [`MetricsError::InvalidTimeResolution`] for a `time_res` that is not a
/// whole number of positive seconds; and the plan build's and the
/// accumulator's own errors (a missing required column, a non-finite
/// accumulator).
pub fn metrics_from_table(
    table: &[RecordBatch],
    catalogue: &Catalogue,
    time_res: Duration,
    setpoint_deadband_c: Option<f64>,
) -> Result<FullSimulationMetrics, MetricsError> {
    metrics_from_table_with_guards(
        table,
        catalogue,
        time_res,
        setpoint_deadband_c,
        HvacCopGuards::default(),
    )
}

/// [`metrics_from_table`] with the seasonal COP guard thresholds given
/// directly, so a caller can score a table against custom low-load and
/// minimum-runtime gates. The guards are validated before any batch is
/// scanned.
///
/// # Errors
///
/// [`MetricsError::InvalidCopGuards`] for a guard threshold that is not a
/// valid bound, and the errors [`metrics_from_table`] documents.
pub fn metrics_from_table_with_guards(
    table: &[RecordBatch],
    catalogue: &Catalogue,
    time_res: Duration,
    setpoint_deadband_c: Option<f64>,
    cop_guards: HvacCopGuards,
) -> Result<FullSimulationMetrics, MetricsError> {
    cop_guards.validate()?;
    // The step resolution: a whole number of positive seconds, the rule
    // the config's own validation runs.
    let time_res_ms = time_res.num_milliseconds();
    if time_res_ms <= 0 || time_res_ms % 1000 != 0 {
        return Err(MetricsError::InvalidTimeResolution);
    }
    let time_res_secs =
        u32::try_from(time_res.num_seconds()).map_err(|_| MetricsError::InvalidTimeResolution)?;

    let total_rows: usize = table.iter().map(|batch| batch.num_rows()).sum();
    if total_rows == 0 {
        return Err(MetricsError::EmptyTable);
    }

    let time_label = time_field();
    let schema = table[0].schema();
    // One table, one layout: every batch carries the first batch's fields,
    // in order, so one schema check covers the table.
    for (index, batch) in table.iter().enumerate() {
        let batch_schema = batch.schema();
        let fields = batch_schema.fields();
        if fields != schema.fields() {
            let first_fields = schema.fields();
            let column = (0..fields.len().max(first_fields.len()))
                .find(|&i| fields.get(i) != first_fields.get(i))
                .and_then(|i| fields.get(i).or(first_fields.get(i)))
                .map(|field| field.name().clone())
                .unwrap_or_default();
            return Err(MetricsError::InconsistentBatches {
                batch: index,
                column,
            });
        }
    }

    // No `Step Count` column: a reduced table's rows are periods, not
    // steps, and its step counts are not a timestep stream.
    if schema
        .fields()
        .iter()
        .any(|field| field.name() == STEP_COUNT_COLUMN)
    {
        return Err(MetricsError::NonTimestepTable(format!(
            "the table carries a `{STEP_COUNT_COLUMN}` column: a reduced table's rows are \
             periods, not steps"
        )));
    }

    // Every column resolves through the catalogue: a column whose Arrow
    // type contradicts its declaration is an error naming it. A column the
    // catalogue declares nothing for has nothing to contradict, and no
    // metrics input reads it.
    for field in schema.fields() {
        let declared: Option<DataType> = if field.name() == time_label.name() {
            Some(time_label.data_type().clone())
        } else {
            catalogue
                .resolve(field.name())
                .map(|def| variable_field(def).data_type().clone())
        };
        let Some(declared) = declared else {
            continue;
        };
        if field.data_type() != &declared {
            return Err(MetricsError::ColumnTypeMismatch {
                column: field.name().clone(),
                expected: declared.to_string(),
                found: field.data_type().to_string(),
            });
        }
    }

    // The `Time` column, wherever the schema puts it.
    let time_index = schema
        .fields()
        .iter()
        .position(|field| field.name() == time_label.name())
        .ok_or_else(|| {
            MetricsError::NonTimestepTable("the table carries no Time column".to_string())
        })?;

    // Consecutive `Time` values differ by exactly `time_res`, across the
    // batch boundaries too: the first offending pair names the mismatch,
    // a null slot names itself (the value buffer's raw 0-ms slot is not
    // the row's reading).
    let mut first_time_ms: Option<i64> = None;
    let mut previous_ms: Option<i64> = None;
    let mut rows_before = 0usize;
    for batch in table {
        let times = batch
            .column(time_index)
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .ok_or_else(|| MetricsError::ColumnTypeMismatch {
                column: time_label.name().clone(),
                expected: time_label.data_type().to_string(),
                found: batch.schema().field(time_index).data_type().to_string(),
            })?;
        for row in 0..batch.num_rows() {
            if times.is_null(row) {
                return Err(MetricsError::NonTimestepTable(format!(
                    "a null Time value at row {}",
                    rows_before + row
                )));
            }
            let current = times.value(row);
            if first_time_ms.is_none() {
                first_time_ms = Some(current);
            }
            if let Some(previous) = previous_ms
                && current - previous != time_res_ms
            {
                return Err(MetricsError::NonTimestepTable(format!(
                    "consecutive Time values {} and {} differ by {} ms, not the time \
                     resolution's {time_res_ms} ms",
                    naive_local_clock(previous),
                    naive_local_clock(current),
                    current - previous,
                )));
            }
            previous_ms = Some(current);
        }
        rows_before += batch.num_rows();
    }
    let first_time_ms = first_time_ms.ok_or(MetricsError::EmptyTable)?;

    // The calendar year the coverage reads: the first `Time` value's year.
    let coverage_year = DateTime::from_timestamp_millis(first_time_ms)
        .ok_or_else(|| {
            MetricsError::NonTimestepTable(format!(
                "the first Time value {first_time_ms} ms is outside the calendar range"
            ))
        })?
        .naive_utc()
        .year();

    let value_indices: Vec<usize> = (0..schema.fields().len())
        .filter(|index| *index != time_index)
        .collect();
    let names: Vec<String> = value_indices
        .iter()
        .map(|&index| schema.field(index).name().clone())
        .collect();
    if catalogue.is_multi_zone() && catalogue.zone_metric_specs().is_empty() {
        return Err(MetricsError::MissingRequiredColumn(
            "multi-zone zone metadata (conditioning, floor area, HVAC service, and setpoint axes)"
                .to_string(),
        ));
    }
    let plan = MetricsInputPlan::build_from_names_with_zones(
        &names,
        setpoint_deadband_c,
        catalogue.equipment_declared_end_uses(),
        catalogue.zone_metric_specs(),
    )?;
    let mut calculator = MetricsCalculator::for_coverage_year_with_guards(
        plan,
        time_res_secs,
        coverage_year,
        cop_guards,
    )?;

    // Every row, in table order, through the accumulator the run feeds
    // per step: the same aggregation, the same values. The validity buffer
    // is the in-run row's writer's packed words, rebuilt from the table's
    // Arrow nullability: a null cell reads as null, exactly as an unwritten
    // slot does in-run, so the two feeds score one table on bits.
    let mut row_buf: Vec<f64> = Vec::with_capacity(names.len());
    let mut validity_buf: Vec<u64> = vec![0; validity_word_count(names.len())];
    for batch in table {
        let mut value_columns = Vec::with_capacity(value_indices.len());
        for (slot, &index) in value_indices.iter().enumerate() {
            let column = batch
                .column(index)
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or_else(|| MetricsError::ColumnTypeMismatch {
                    column: names[slot].clone(),
                    expected: DataType::Float64.to_string(),
                    found: batch.schema().field(index).data_type().to_string(),
                })?;
            value_columns.push(column);
        }
        for row in 0..batch.num_rows() {
            row_buf.clear();
            validity_buf.fill(0);
            for (slot, column) in value_columns.iter().enumerate() {
                // A null carries no value: the slot stays unwritten, the
                // value buffer's 0.0 ignored, matching the row plan's
                // zero-filled row.
                if column.is_null(row) {
                    row_buf.push(0.0);
                } else {
                    row_buf.push(column.value(row));
                    mark_validity_bit(&mut validity_buf, slot);
                }
            }
            calculator.accumulate_row_with_validity(&row_buf, &validity_buf)?;
        }
    }
    calculator.finish()
}

/// Whether a resolved zone input carries at least one per-zone setpoint
/// column (scheduled or runtime, heating or cooling).
fn zone_has_setpoint_columns(zone: &ZoneMetricInputs) -> bool {
    zone.heating.scheduled_slot.is_some()
        || zone.heating.runtime_slot.is_some()
        || zone.cooling.scheduled_slot.is_some()
        || zone.cooling.runtime_slot.is_some()
}

/// Resolves each multi-zone metric input's columns against the producer
/// surface. Missing per-zone temperature (emitted from verbosity 2) or
/// required setpoint telemetry (emitted from verbosity 7) for an eligible
/// zone is a typed plan error naming the zone, label, and minimum verbosity
/// rather than a silent zero.
fn build_zone_metric_inputs(
    available: &[String],
    zones: &[ZoneMetricSpec],
    deadband_c: f64,
) -> Result<Vec<ZoneMetricInputs>, MetricsError> {
    let mut inputs = Vec::with_capacity(zones.len());
    for zone in zones {
        let label = &zone.display_name;
        let temperature_slot = required_slot(available, &format!("Temperature - {label} (C)"))
            .map_err(|_| {
                MetricsError::MissingRequiredColumn(format!(
                    "per-zone temperature for zone '{}' (Temperature - {label} (C), emitted from verbosity 2)",
                    zone.zone_key
                ))
            })?;
        let heating = AxisSetpointSnapshot {
            scheduled_slot: optional_slot(
                available,
                &[&format!("Scheduled Heating Setpoint - {label} (C)")],
            )?,
            runtime_slot: optional_slot(
                available,
                &[&format!("Runtime Heating Setpoint - {label} (C)")],
            )?,
        };
        let cooling = AxisSetpointSnapshot {
            scheduled_slot: optional_slot(
                available,
                &[&format!("Scheduled Cooling Setpoint - {label} (C)")],
            )?,
            runtime_slot: optional_slot(
                available,
                &[&format!("Runtime Cooling Setpoint - {label} (C)")],
            )?,
        };
        let multi_head_slots = if zone.multi_head {
            Some((
                required_slot(
                    available,
                    &format!("Multi-Head HVAC Electric Power - {label} (W)"),
                )?,
                required_slot(
                    available,
                    &format!("Multi-Head Unmet Heating - {label} (W)"),
                )?,
                required_slot(
                    available,
                    &format!("Multi-Head Unmet Cooling - {label} (W)"),
                )?,
            ))
        } else {
            None
        };
        let hvac_heating_slot_name = format!("HVAC Heating Delivered - {label} (W)");
        let hvac_cooling_slot_name = format!("HVAC Cooling Delivered - {label} (W)");
        let (hvac_heating, hvac_cooling) = if zone.multi_head {
            // A multi-head zone's five-field metrics contract requires both
            // delivered columns, so an absent slot fails closed at plan build
            // instead of fabricating 0.0 kWh at finish.
            (
                Some(required_slot(available, &hvac_heating_slot_name)?),
                Some(required_slot(available, &hvac_cooling_slot_name)?),
            )
        } else {
            (
                optional_slot(available, &[&hvac_heating_slot_name])?,
                optional_slot(available, &[&hvac_cooling_slot_name])?,
            )
        };
        let envelope = ZoneEnvelopeSlots {
            window_solar: optional_slot(
                available,
                &[&format!("Window Transmitted Solar Gain - {label} (W)")],
            )?,
            wall: optional_slot(available, &[&format!("Wall Heat Gain - {label} (W)")])?,
            floor: optional_slot(available, &[&format!("Floor Heat Gain - {label} (W)")])?,
            roof: optional_slot(available, &[&format!("Roof Heat Gain - {label} (W)")])?,
            window: optional_slot(available, &[&format!("Window Heat Gain - {label} (W)")])?,
            internal_mass: optional_slot(
                available,
                &[&format!("Internal Mass Heat Gain - {label} (W)")],
            )?,
            infiltration: optional_slot(
                available,
                &[&format!("Infiltration Heat Gain - {label} (W)")],
            )?,
            forced_ventilation: optional_slot(
                available,
                &[&format!("Forced Ventilation Heat Gain - {label} (W)")],
            )?,
            natural_ventilation: optional_slot(
                available,
                &[&format!("Natural Ventilation Heat Gain - {label} (W)")],
            )?,
            interior_lwr: optional_slot(
                available,
                &[&format!("Interior LWR Exchange - {label} (W)")],
            )?,
            internal_gains: optional_slot(
                available,
                &[&format!("Internal Heat Gain - {label} (W)")],
            )?,
            hvac_heating,
            hvac_cooling,
            interzone_partition: optional_slot(
                available,
                &[&format!("Interzone Partition Heat Gain - {label} (W)")],
            )?,
            interzone_sensible: optional_slot(
                available,
                &[&format!("Interzone Sensible Heat Gain - {label} (W)")],
            )?,
        };
        // Each declared axis is required independently. Accepting whichever
        // axis survives a report projection would silently score a dual-axis
        // zone against an incomplete band.
        for (axis, required, scheduled, runtime) in [
            (
                "heating",
                zone.has_heating_setpoint,
                heating.scheduled_slot,
                heating.runtime_slot,
            ),
            (
                "cooling",
                zone.has_cooling_setpoint,
                cooling.scheduled_slot,
                cooling.runtime_slot,
            ),
        ] {
            if zone.is_conditioned && required && scheduled.is_none() && runtime.is_none() {
                return Err(MetricsError::MissingRequiredColumn(format!(
                    "per-zone {axis} setpoint for conditioned zone '{}' (no scheduled or runtime {axis} setpoint column for label '{label}'; emitted from verbosity 7)",
                    zone.zone_key
                )));
            }
        }
        let (multi_head_hvac_electric, multi_head_unmet_heating, multi_head_unmet_cooling) =
            match multi_head_slots {
                Some((electric, unmet_heating, unmet_cooling)) => {
                    (Some(electric), Some(unmet_heating), Some(unmet_cooling))
                }
                None => (None, None, None),
            };
        inputs.push(ZoneMetricInputs {
            zone_key: zone.zone_key.clone(),
            display_name: zone.display_name.clone(),
            zone_id: zone.zone_id,
            floor_area_m2: zone.floor_area_m2,
            is_conditioned: zone.is_conditioned,
            served_by_hvac: zone.served_by_hvac,
            multi_head: zone.multi_head,
            deadband_c,
            temperature_slot,
            heating,
            cooling,
            envelope,
            multi_head_hvac_electric,
            multi_head_unmet_heating,
            multi_head_unmet_cooling,
        });
    }
    inputs.sort_by_key(|input| input.zone_id);
    Ok(inputs)
}

fn discover_end_use_slots(
    available: &[String],
    total_electric_power_slot: usize,
    grid_power_slot: usize,
) -> Result<Vec<(String, usize)>, MetricsError> {
    let mut columns = Vec::new();
    for (slot, name) in available.iter().enumerate() {
        if slot == total_electric_power_slot || slot == grid_power_slot {
            continue;
        }
        // Match end-use aggregate columns via the central naming API.
        // Columns use the form "{EndUse Display Name} End Use Electric Power (kW)".
        if let Some(end_use_key) = crate::columns::parse_end_use_electric_power_column_key(name) {
            columns.push((end_use_key, slot));
        }
    }
    Ok(columns)
}

/// Returns true if the catalogue's typed equipment end-use table pairs at
/// least one equipment whose per-equipment electric power column the
/// producer surface carries with the given `EndUse`.
///
/// Used to gate the missing-aggregate-column error on the actual presence of
/// equipment for that end-use category.
#[cfg_attr(not(feature = "observe"), allow(dead_code))]
pub(crate) fn equipment_end_uses_have(
    equipment_end_uses: &[(String, EndUse)],
    available: &[String],
    target: &EndUse,
) -> bool {
    equipment_end_uses.iter().any(|(name, end_use)| {
        end_use == target
            && available
                .iter()
                .any(|column| column == &format!("{name} {ELECTRIC_POWER_SUFFIX}"))
    })
}

/// Derives per-end-use equipment counts from the catalogue's typed
/// equipment end-use table, counting every equipment whose per-equipment
/// electric power column the producer surface carries.
#[cfg(feature = "observe")]
fn compute_equipment_counts(
    equipment_end_uses: &[(String, EndUse)],
    available: &[String],
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for (name, end_use) in equipment_end_uses {
        let column = format!("{name} {ELECTRIC_POWER_SUFFIX}");
        if available.iter().any(|candidate| candidate == &column) {
            *counts.entry(end_use.as_str().to_string()).or_insert(0) += 1;
        }
    }
    counts
}

/// The producer surface's position of a required metrics column.
fn required_slot(available: &[String], name: &str) -> Result<usize, MetricsError> {
    available
        .iter()
        .position(|candidate| candidate == name)
        .ok_or_else(|| MetricsError::MissingRequiredColumn(name.to_owned()))
}

fn optional_slot(available: &[String], candidates: &[&str]) -> Result<Option<usize>, MetricsError> {
    for name in candidates {
        if let Some(slot) = available.iter().position(|candidate| candidate == name) {
            return Ok(Some(slot));
        }
    }
    Ok(None)
}

/// Resolves the setpoint inputs the metrics read: the exact indoor
/// temperature column and the heating and cooling setpoint chains, each
/// tier optional. `None` when the surface carries no indoor temperature
/// column or no setpoint chain at all: the comfort and unmet-hour metrics
/// report their own absence rather than a fabricated band. The deadband is
/// the config's value, or the shared default when the run declared none.
fn discover_setpoint_inputs(
    available: &[String],
    config_deadband: Option<f64>,
) -> Result<Option<SetpointInputs>, MetricsError> {
    let heating = AxisSetpointInputs {
        scheduled_slot: optional_slot(available, &[SCHEDULED_HEATING_SETPOINT_COL])?,
        runtime_slot: optional_slot(available, &[RUNTIME_HEATING_SETPOINT_COL])?,
    };
    let cooling = AxisSetpointInputs {
        scheduled_slot: optional_slot(available, &[SCHEDULED_COOLING_SETPOINT_COL])?,
        runtime_slot: optional_slot(available, &[RUNTIME_COOLING_SETPOINT_COL])?,
    };
    let has_axis = heating.scheduled_slot.is_some()
        || heating.runtime_slot.is_some()
        || cooling.scheduled_slot.is_some()
        || cooling.runtime_slot.is_some();
    let Some(zone_temperature_slot) = optional_slot(available, &[INDOOR_TEMPERATURE_C])? else {
        return Ok(None);
    };
    if !has_axis {
        return Ok(None);
    }

    Ok(Some(SetpointInputs {
        heating,
        cooling,
        zone_temperature_slot,
        deadband_c: config_deadband.unwrap_or(DEFAULT_SETPOINT_DEADBAND_C),
    }))
}

/// Reads one axis's setpoint slot, `Null` when the surface carries no such
/// column.
fn read_axis_slot(values: &RowView<'_>, slot: Option<usize>) -> SlotValue {
    slot.map_or(SlotValue::Null, |slot| values.slot(slot))
}

/// Whether a slot carries a finite reading (including the disabled
/// sentinels): the evidence that a run ever wrote setpoint data.
fn is_finite_slot(value: SlotValue) -> bool {
    matches!(value, SlotValue::Finite(_))
}

/// Resolves one axis's effective setpoint for a step from its two tiers,
/// and whether the row carried partial (non-finite) data that blocked
/// resolution.
///
/// A finite runtime value wins, including a valid `0.0` override. A null
/// runtime falls back to the scheduled tier. A non-finite runtime is
/// partial data and never falls back. A disabled sentinel in either tier
/// disables the axis (`None`), not partial: the axis is deliberately off,
/// not missing. An axis with no data in either tier is unserved, not
/// partial.
fn effective_axis_setpoint(
    runtime: SlotValue,
    scheduled: SlotValue,
    disabled_c: f64,
) -> (Option<f64>, bool) {
    match runtime {
        SlotValue::Finite(value) => ((value != disabled_c).then_some(value), false),
        SlotValue::NonFinite => (None, true),
        SlotValue::Null => match scheduled {
            SlotValue::Finite(value) => ((value != disabled_c).then_some(value), false),
            SlotValue::NonFinite => (None, true),
            SlotValue::Null => (None, false),
        },
    }
}

/// A peak value as its snapshot form: `None` for a non-finite value (the
/// `NEG_INFINITY` sentinel an end use holds before its first finite
/// reading), `Some` for a finite one.
fn peak_finite(peak: f64) -> Option<f64> {
    peak.is_finite().then_some(peak)
}

/// The peak value a snapshot's form restores to: the `NEG_INFINITY`
/// sentinel back from `None`, the finite value from `Some`.
fn peak_non_finite_or(peak: Option<f64>) -> f64 {
    peak.unwrap_or(f64::NEG_INFINITY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::{
        array::{ArrayRef, Float64Array},
        datatypes::{DataType, Field, Schema},
        record_batch::RecordBatch,
    };
    use chrono::{Duration, FixedOffset, TimeZone};
    use std::sync::Arc;

    /// The calculator for a test schema: the input plan built from the
    /// schema's own value-column names (a leading `Time` column skipped,
    /// the union-schema convention), then fed rows extracted from batches.
    fn calc_for(
        schema: &Schema,
        time_res_secs: u32,
        config: &SimulationConfig,
    ) -> MetricsCalculator {
        let plan = plan_for(schema, config);
        MetricsCalculator::new(plan, time_res_secs, config).expect("calculator builds")
    }

    fn plan_for(schema: &Schema, config: &SimulationConfig) -> MetricsInputPlan {
        plan_for_with_equipment(schema, config, &[])
    }

    /// The plan builder over stated equipment end-use pairs (the
    /// catalogue's typed table).
    fn plan_for_with_equipment(
        schema: &Schema,
        config: &SimulationConfig,
        equipment_end_uses: &[(String, hares_types::EndUse)],
    ) -> MetricsInputPlan {
        let names: Vec<String> = schema
            .fields()
            .iter()
            .skip(usize::from(
                schema.fields().first().is_some_and(|f| f.name() == "Time"),
            ))
            .map(|f| f.name().clone())
            .collect();
        MetricsInputPlan::build(&names, config, equipment_end_uses).expect("metrics plan builds")
    }

    /// Feeds every row of the batch, in order: the same values the
    /// producer row carried, one `accumulate_row` per row.
    fn accumulate(calc: &mut MetricsCalculator, batch: &RecordBatch) -> Result<(), MetricsError> {
        for r in 0..batch.num_rows() {
            let row: Vec<f64> = batch
                .columns()
                .iter()
                .map(|c| {
                    c.as_any()
                        .downcast_ref::<Float64Array>()
                        .expect("f64 column")
                        .value(r)
                })
                .collect();
            calc.accumulate_row(&row)?;
        }
        Ok(())
    }

    /// Feeds one row whose slots may be unwritten: the values and the packed
    /// validity the row plan's writer would hand over. A `None` slot stays
    /// unwritten (null); a written value, including a non-finite one, is
    /// valid.
    fn accumulate_row_opt(
        calc: &mut MetricsCalculator,
        row: &[Option<f64>],
    ) -> Result<(), MetricsError> {
        let values: Vec<f64> = row.iter().map(|value| value.unwrap_or(0.0)).collect();
        let mut validity = vec![0u64; validity_word_count(row.len())];
        for (slot, value) in row.iter().enumerate() {
            if value.is_some() {
                mark_validity_bit(&mut validity, slot);
            }
        }
        calc.accumulate_row_with_validity(&values, &validity)
    }

    fn test_config(deadband: Option<f64>) -> SimulationConfig {
        SimulationConfig {
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: hares_input::DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .unwrap(),
            duration: Duration::hours(1),
            time_res: Duration::hours(1),
            reports: Vec::new(),
            diagnostics: false,
            metrics: false,
            output_chunk_size: 16,
            master_seed: 0,
            setpoint_deadband_c: deadband,
            civil_timezone: None,
            site_location: hares_input::SiteLocationOverride::default(),
            max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: hares_input::HealthPolicy::default(),
            first_hour_interpolation: hares_input::FirstHour::default(),
            weather_year: hares_input::WeatherYear::default(),
            warmup: hares_input::Warmup::default(),
            strict_envelope_lut: false,
            physics_profile: hares_input::PhysicsProfile::default(),
        }
    }

    fn test_config_full_year(year: i32, deadband: Option<f64>) -> SimulationConfig {
        // ASHRAE HoF 2021 Ch.15: non-leap year = 8760 h, leap year = 8784 h.
        let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let total_hours: i64 = if is_leap {
            8_784
        } else {
            HOURS_PER_YEAR as i64
        };
        SimulationConfig {
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: hares_input::DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(year, 1, 1, 0, 0, 0)
                .single()
                .unwrap(),
            duration: Duration::hours(total_hours),
            time_res: Duration::hours(1),
            reports: Vec::new(),
            diagnostics: false,
            metrics: false,
            output_chunk_size: 16,
            master_seed: 0,
            setpoint_deadband_c: deadband,
            civil_timezone: None,
            site_location: hares_input::SiteLocationOverride::default(),
            max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: hares_input::HealthPolicy::default(),
            first_hour_interpolation: hares_input::FirstHour::default(),
            weather_year: hares_input::WeatherYear::default(),
            warmup: hares_input::Warmup::default(),
            strict_envelope_lut: false,
            physics_profile: hares_input::PhysicsProfile::default(),
        }
    }

    /// The base test config with the seasonal COP guard thresholds given
    /// directly: the fields `MetricsCalculator::new` reads into
    /// `HvacCopGuards`.
    fn test_config_with_guards(
        min_runtime_fraction: f64,
        min_delivered_j: f64,
    ) -> SimulationConfig {
        let mut config = test_config(None);
        config.metrics_min_hvac_runtime_fraction = min_runtime_fraction;
        config.metrics_min_hvac_delivered_j = min_delivered_j;
        config
    }

    fn build_batch(columns: Vec<(&str, Vec<f64>)>) -> RecordBatch {
        let fields = columns
            .iter()
            .map(|(name, _)| Field::new(*name, DataType::Float64, false))
            .collect::<Vec<_>>();
        let arrays: Vec<ArrayRef> = columns
            .into_iter()
            .map(|(_, values)| Arc::new(Float64Array::from(values)) as ArrayRef)
            .collect();
        let schema = Arc::new(Schema::new(fields));
        RecordBatch::try_new(schema, arrays).expect("record batch")
    }

    fn schema_from_columns(names: &[&str]) -> Schema {
        Schema::new(
            names
                .iter()
                .map(|name| Field::new(*name, DataType::Float64, false))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn total_energy_matches_accumulated_rows() {
        // 2026 is not a leap year → full year = 8760 hours.
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let config = test_config_full_year(2026, None);
        let mut calc = calc_for(&schema, 3600, &config);

        let rows = 8_760;
        let batch = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![1.0; rows]),
            ("HVAC Heating End Use Electric Power (kW)", vec![1.0; rows]),
        ]);
        accumulate(&mut calc, &batch).unwrap();
        let metrics = calc.finish().unwrap();

        assert!((metrics.total_energy_kwh.net_energy_kwh - 8_760.0).abs() < 1e-9);
        assert!((metrics.total_energy_kwh.duration_hours - 8_760.0).abs() < 1e-9);
        assert_eq!(metrics.coverage, SimulationCoverage::FullYear);
        assert!((metrics.simulation_duration_hours - 8_760.0).abs() < 1e-9);
    }

    #[test]
    fn peak_power_uses_max_across_batches() {
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "EV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        let b1 = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![2.0, 4.0]),
            ("EV End Use Electric Power (kW)", vec![1.0, 3.5]),
        ]);
        let b2 = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![3.0, 5.0]),
            ("EV End Use Electric Power (kW)", vec![2.5, 6.2]),
        ]);
        accumulate(&mut calc, &b1).unwrap();
        accumulate(&mut calc, &b2).unwrap();
        let accumulator_peak_w = calc.snapshot().accumulators.peak_by_end_use["ev"];
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.peak_power_kw.per_end_use["ev"], 6.2);
        assert_eq!(
            accumulator_peak_w,
            Some(6200.0),
            "the accumulator and its checkpoint section stay in SI watts"
        );
    }

    /// An all-negative end-use series (PV generation reads negative) keeps
    /// its signed peak: the least negative reading finalizes as a negative
    /// kW value, never clamped to zero.
    #[test]
    fn peak_power_keeps_signed_negative_peaks() {
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        let batch = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 1.0]),
            ("PV End Use Electric Power (kW)", vec![-3.0, -1.25]),
        ]);
        accumulate(&mut calc, &batch).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.peak_power_kw.per_end_use["pv"], -1.25);
    }

    /// An end use whose every reading is zero reports zero kW, not the
    /// `NEG_INFINITY` sentinel, and conversion preserves the reading's sign.
    #[test]
    fn peak_power_preserves_zero_readings_and_their_sign() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);

        for reading in [0.0, -0.0] {
            let mut calc = calc_for(&schema, 3600, &test_config(None));
            let batch = build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 1.0]),
                (
                    "HVAC Heating End Use Electric Power (kW)",
                    vec![reading, reading],
                ),
            ]);
            accumulate(&mut calc, &batch).unwrap();
            let metrics = calc.finish().unwrap();

            let reported = metrics.peak_power_kw.per_end_use["hvac_heating"];
            assert_eq!(reported, 0.0);
            assert_eq!(
                reported.to_bits(),
                reading.to_bits(),
                "a {reading:?} reading keeps its sign through W accumulation and kW reporting"
            );
        }
    }

    /// A checkpoint's peak section stores SI watts and a restored run
    /// finalizes the same peaks in kW: the conversion happens at the
    /// reporting boundary only, so v32 snapshots resume cleanly.
    #[test]
    fn restored_checkpoint_peaks_finalize_as_kilowatts() {
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "EV End Use Electric Power (kW)"]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 3600, &config);
        accumulate(
            &mut source,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0, 1.0]),
                ("EV End Use Electric Power (kW)", vec![1.6, 0.4]),
            ]),
        )
        .unwrap();
        let snapshot = source.snapshot();
        assert_eq!(
            snapshot.accumulators.peak_by_end_use["ev"],
            Some(1600.0),
            "the checkpoint's peak section stores SI watts"
        );

        let mut resumed = calc_for(&schema, 3600, &config);
        resumed
            .apply_snapshot(&snapshot)
            .expect("the snapshot restores");
        let metrics = resumed.finish().unwrap();
        assert_eq!(metrics.peak_power_kw.per_end_use["ev"], 1.6);
    }

    #[test]
    fn comfort_hours_equals_duration_when_all_inside_deadband() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Temperature - Indoor (C)",
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(Some(1.0)));

        let batch = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 1.0, 1.0]),
            ("Temperature - Indoor (C)", vec![21.0, 21.4, 22.0]),
            (SCHEDULED_HEATING_SETPOINT_COL, vec![21.0, 21.0, 21.0]),
            (SCHEDULED_COOLING_SETPOINT_COL, vec![22.0, 22.0, 22.0]),
        ]);
        accumulate(&mut calc, &batch).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(3.0));
        assert_eq!(metrics.unmet_load_hours, Some(0.0));
    }

    #[test]
    fn verbosity_zero_schema_returns_none_for_gated_metrics() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![1.0, 2.0])]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, None);
        assert_eq!(metrics.unmet_load_hours, None);
    }

    #[test]
    fn renewable_fraction_uses_abs_for_negative_pv() {
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![4.0, 4.0]),
                ("PV End Use Electric Power (kW)", vec![-2.0, -1.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        // Gross load per row = net total + self-consumed PV generation:
        // (4+2) + (4+1) = 11 kWh; PV generated 3 kWh → fraction 3/11.
        // The old denominator (positive part of the net column, 8 kWh)
        // ignored self-consumed PV and understated the load.
        assert_eq!(metrics.renewable_energy_fraction, Some(3.0 / 11.0));
        // Identity: net = gross_consumption − gross_pv (PV-only export).
        assert!(
            (metrics.total_energy_kwh.net_energy_kwh
                - (metrics.total_energy_kwh.gross_consumption_kwh
                    - metrics.total_energy_kwh.gross_pv_generation_kwh))
                .abs()
                < 1e-9
        );
    }

    /// A net-positive home (exports more than it imports over the period)
    /// reports a renewable fraction above 1.0 — its PV covers more than
    /// 100 % of the load behind the meter. Clamping to 1.0 would erase
    /// exactly that signal. Pins the documented unclamped contract.
    #[test]
    fn renewable_fraction_exceeds_one_for_net_exporter() {
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        // Net meter −2 kW (exporting) while PV generates 5 kW: load behind
        // the meter is −2 + 5 = 3 kWh, PV is 5 kWh → fraction 5/3 > 1.0.
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![-2.0]),
                ("PV End Use Electric Power (kW)", vec![-5.0]),
            ]),
        )
        .unwrap();
        let m = calc.finish().unwrap();
        assert_eq!(m.renewable_energy_fraction, Some(5.0 / 3.0));
        assert!(m.renewable_energy_fraction.unwrap() > 1.0);
    }

    /// Randomized energy-identity property: for any sign pattern of net
    /// total and PV columns,
    ///   gross_consumption − gross_pv − net == −Σ min(total + pv_gen, 0)·dt
    /// exactly — the right-hand side is the documented battery/export caveat:
    /// zero for PV-only-export rows (load ≥ 0 after self-consumption), equal
    /// to clipped export otherwise. 256 deterministic cases (SplitMix64).
    #[test]
    fn energy_identity_holds_over_randomized_sign_patterns() {
        let mut state = 0xB5297A4D_u64;
        let mut next_f64 = move || {
            state = state.wrapping_add(0x9E3779B97F4A7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^= z >> 31;
            (z >> 11) as f64 / (1u64 << 53) as f64
        };

        for case in 0..256 {
            let n_rows = 1 + (next_f64() * 24.0) as usize;
            // Net total spans export..heavy import; PV column negative when
            // generating (signed) with occasional NaN rows excluded by design.
            let total: Vec<f64> = (0..n_rows).map(|_| (next_f64() - 0.4) * 20.0).collect();
            let pv: Vec<f64> = (0..n_rows)
                .map(|_| {
                    if next_f64() < 0.5 {
                        -next_f64() * 10.0
                    } else {
                        0.0
                    }
                })
                .collect();

            let schema =
                schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
            let mut calc = calc_for(&schema, 3600, &test_config(None));
            accumulate(
                &mut calc,
                &build_batch(vec![
                    (TOTAL_ELECTRIC_POWER_KW, total.clone()),
                    ("PV End Use Electric Power (kW)", pv.clone()),
                ]),
            )
            .unwrap();
            let full = calc.finish().unwrap();
            let m = &full.total_energy_kwh;

            // Reference computation, straight from the documented semantics.
            let mut exp_net = 0.0;
            let mut exp_consumption = 0.0;
            let mut exp_pv = 0.0;
            for (&t, &p) in total.iter().zip(&pv) {
                let pv_gen = if p < 0.0 { p.abs() } else { 0.0 };
                exp_net += t;
                exp_consumption += (t + pv_gen).max(0.0);
                exp_pv += pv_gen;
            }
            let lhs = m.gross_consumption_kwh - m.gross_pv_generation_kwh - m.net_energy_kwh;
            let rhs = exp_consumption - exp_pv - exp_net;
            assert!(
                (lhs - rhs).abs() < 1e-9,
                "case {case}: identity residual {lhs:.6e} vs reference {rhs:.6e} \
                 (net={:.3}, consumption={:.3}, pv={:.3})",
                m.net_energy_kwh,
                m.gross_consumption_kwh,
                m.gross_pv_generation_kwh
            );
            // And the accumulators themselves match the reference exactly.
            assert!(
                (m.net_energy_kwh - exp_net).abs() < 1e-9,
                "case {case}: net"
            );
            assert!(
                (m.gross_consumption_kwh - exp_consumption).abs() < 1e-9,
                "case {case}: gross consumption"
            );
            assert!(
                (m.gross_pv_generation_kwh - exp_pv).abs() < 1e-9,
                "case {case}: gross pv"
            );
        }
    }

    /// The documented energy identity — `TotalEnergyKwh`: "net ==
    /// gross_consumption − gross_pv holds whenever PV is the only export
    /// source" — must survive a non-finite net-total row, an input class the
    /// calculator explicitly handles elsewhere (`guarded_power_value`
    /// returns None for it and `nan_step_count` counts it). On such a row
    /// the PV column can still carry real, finite generation: the hoisted
    /// per-row `pv_gen_kw` accumulates it while the net and
    /// gross-consumption paths skip the row, so the triple silently stops
    /// closing (and `renewable_energy_fraction` divides a numerator that
    /// counted the row by a denominator that did not).
    #[test]
    fn energy_identity_holds_across_non_finite_total_rows() {
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        // Row 0: meter total non-finite (sensor dropout), PV generating 2 kW.
        // Row 1: healthy import row, no PV. PV is the only export source.
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![f64::NAN, 4.0]),
                ("PV End Use Electric Power (kW)", vec![-2.0, 0.0]),
            ]),
        )
        .unwrap();
        let m = &calc.finish().unwrap().total_energy_kwh;
        let residual = m.net_energy_kwh - (m.gross_consumption_kwh - m.gross_pv_generation_kwh);
        assert!(
            residual.abs() < 1e-9,
            "documented identity net == gross_consumption − gross_pv violated by \
             {residual:.6} kWh (net={:.3}, consumption={:.3}, pv={:.3}): the PV \
             accumulator counted generation on a row whose non-finite total made \
             the net and gross-consumption accumulators skip it",
            m.net_energy_kwh,
            m.gross_consumption_kwh,
            m.gross_pv_generation_kwh
        );
    }

    #[test]
    fn renewable_fraction_none_without_pv_column() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let calc = calc_for(&schema, 3600, &test_config(None));
        let metrics = calc.finish().unwrap();
        assert_eq!(metrics.renewable_energy_fraction, None);
    }

    #[test]
    fn peak_export_is_zero_when_grid_never_negative() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, GRID_ELECTRIC_POWER_KW]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 2.0, 3.0]),
                (GRID_ELECTRIC_POWER_KW, vec![0.0, 2.0, 1.5]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        assert_eq!(metrics.grid_interaction_metrics.peak_export_kw, 0.0);
        assert_eq!(metrics.grid_interaction_metrics.peak_import_kw, 2.0);
    }

    /// Unmet hours count every step outside the active band, with no
    /// capacity, power, or delivery gate: a home that cannot hold its band
    /// reports the gap even when no capacity column exists at all.
    #[test]
    fn unmet_load_hours_count_rows_outside_the_band_without_a_capacity_gate() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Temperature - Indoor (C)",
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(Some(1.0)));

        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 1.0, 1.0]),
                ("Temperature - Indoor (C)", vec![24.0, 22.0, 24.0]),
                (SCHEDULED_HEATING_SETPOINT_COL, vec![21.0, 21.0, 21.0]),
                (SCHEDULED_COOLING_SETPOINT_COL, vec![22.0, 22.0, 22.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        // Bounds [20.5, 22.5]: rows 0 and 2 sit above the cooling bound.
        assert_eq!(metrics.unmet_load_hours, Some(2.0));
        assert_eq!(metrics.comfort_hours, Some(1.0));
    }

    #[test]
    fn constructor_requires_total_electric_power_column() {
        let schema = schema_from_columns(&["HVAC Heating End Use Electric Power (kW)"]);
        let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        let err = MetricsInputPlan::build(&names, &test_config(None), &[]).unwrap_err();
        assert_eq!(
            err,
            MetricsError::MissingRequiredColumn(TOTAL_ELECTRIC_POWER_KW.to_string())
        );
    }

    #[test]
    fn gas_energy_tracked_when_gas_column_present() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, TOTAL_GAS_POWER_THERMS]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 1.0]),
                (TOTAL_GAS_POWER_THERMS, vec![2.0, 3.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let gas = metrics
            .gas_energy
            .as_ref()
            .expect("gas energy should be present");
        assert!((gas.total_therms - 5.0).abs() < 1e-9);
        assert!((metrics.total_energy_kwh.net_energy_kwh - 2.0).abs() < 1e-9);
        let expected_combined = 2.0
            + Energy::new::<hares_types::si_units::energy::therm>(5.0)
                .get::<kilowatt_hour_marker>();
        assert!((metrics.combined_total_energy_kwh() - expected_combined).abs() < 1e-6);
    }

    #[test]
    fn gas_energy_none_when_no_gas_column() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let calc = calc_for(&schema, 3600, &test_config(None));
        let metrics = calc.finish().unwrap();
        assert!(metrics.gas_energy.is_none());
        assert!((metrics.combined_total_energy_kwh() - 0.0).abs() < 1e-9);
    }

    #[test]
    fn schema_from_build_schema_works_with_metrics_calculator() {
        // Integration test: build_schema output must be accepted by MetricsCalculator.
        let specs = vec![hares_input::hpxml::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "ASHP Heater".to_string(),
            fuel_type: hares_types::FuelType::Electric,
            parameters: serde_json::Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }];
        let schema = crate::build_schema_for_specs(&specs, 1, &[]);
        let result = plan_for(&schema, &test_config(None));
        // The plan carries the resolved slots: assert it built and the
        // calculator accepts it.
        let _calc = MetricsCalculator::new(result, 3600, &test_config(None))
            .expect("MetricsCalculator should accept a plan from build_schema output");
    }

    #[test]
    fn electric_and_gas_metrics_both_populated() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            TOTAL_GAS_POWER_THERMS,
            "Temperature - Indoor (C)",
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(Some(1.0)));

        let rows = 24;
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0; rows]),
                (TOTAL_GAS_POWER_THERMS, vec![0.5; rows]),
                ("Temperature - Indoor (C)", vec![21.5; rows]),
                (SCHEDULED_HEATING_SETPOINT_COL, vec![21.0; rows]),
                (SCHEDULED_COOLING_SETPOINT_COL, vec![23.0; rows]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert!(
            metrics.total_energy_kwh.net_energy_kwh > 0.0,
            "annual electric energy must be > 0"
        );
        assert!(
            metrics.comfort_hours.unwrap_or(0.0) > 0.0,
            "comfort hours must be > 0"
        );
        assert!(
            metrics.grid_interaction_metrics.peak_import_kw > 0.0,
            "peak demand must be > 0"
        );
        let gas = metrics.gas_energy.expect("gas energy must be present");
        assert!(gas.total_therms > 0.0, "gas therms must be > 0");
        assert!(gas.total_kwh_equivalent > 0.0, "gas kWh must be > 0");
    }

    /// Crossed runtime bounds can put the zone below heating and above
    /// cooling at once. Their signed gaps cancel in the unmet-load column,
    /// but the step is still outside both active bounds and must be unmet.
    #[test]
    fn crossed_setpoint_bands_are_unmet_when_the_signed_gaps_cancel() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(Some(1.0)));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0]),
                (INDOOR_TEMPERATURE_C, vec![21.0]),
                (SCHEDULED_HEATING_SETPOINT_COL, vec![22.0]),
                (SCHEDULED_COOLING_SETPOINT_COL, vec![20.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(0.0));
        assert_eq!(metrics.unmet_load_hours, Some(1.0));
    }

    /// A row far outside the band is unmet with no capacity, power, or
    /// delivery input at all: the old capacity gate is gone, and the
    /// metric reports the full temperature gap regardless of equipment.
    #[test]
    fn unmet_hours_are_not_gated_on_hvac_capacity() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Temperature - Indoor (C)",
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(Some(1.0)));

        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0]),
                ("Temperature - Indoor (C)", vec![25.0]),
                (SCHEDULED_HEATING_SETPOINT_COL, vec![21.0]),
                (SCHEDULED_COOLING_SETPOINT_COL, vec![22.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(
            metrics.unmet_load_hours,
            Some(1.0),
            "an outside-band step is unmet even with no HVAC delivery columns"
        );
    }

    #[test]
    fn hvac_heating_cop_computed_from_delivered_and_electric() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // 10 kW thermal delivery, 2 kW electric → COP = 10000 Wh / 2000 Wh = 5.0
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0, 2.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![2.0, 2.0]),
                ("HVAC Heating Delivered (W)", vec![10_000.0, 10_000.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let cop = metrics
            .metrics
            .efficiency
            .hvac_heating_cop
            .expect("COP should be present");
        assert!(
            (cop - 5.0).abs() < 1e-9,
            "heating COP should be 5.0, got {cop}"
        );
    }

    /// When the schema lacks the "HVAC Heating Delivered (W)" column (only
    /// emitted at high output verbosity), the thermal numerator is unknown —
    /// COP must be None, never a misleading 0.0. Regression test for the
    /// verbosity-1 case where electric power exists but delivered heat does
    /// not.
    #[test]
    fn hvac_heating_cop_none_without_delivered_column() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0, 2.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![2.0, 2.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        assert_eq!(
            metrics.metrics.efficiency.hvac_heating_cop, None,
            "COP must be None when delivered-heat column is absent (unknown thermal), not 0.0"
        );
    }

    #[test]
    fn hvac_cooling_cop_uses_abs_of_negative_delivery() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // -8000 W cooling (negative = heat removal), 2 kW electric → COP = 8000/2000 = 4.0
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0]),
                ("HVAC Cooling End Use Electric Power (kW)", vec![2.0]),
                ("HVAC Cooling Delivered (W)", vec![-8_000.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let cop = metrics
            .metrics
            .efficiency
            .hvac_cooling_cop
            .expect("COP should be present");
        assert!(
            (cop - 4.0).abs() < 1e-9,
            "cooling COP should be 4.0, got {cop}"
        );
    }

    #[test]
    fn active_delivery_without_electric_draw_reports_runtime_but_no_cop() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config_with_guards(0.0, 0.0));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![0.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![0.0]),
                ("HVAC Heating Delivered (W)", vec![5000.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        let eff = &metrics.metrics.efficiency;

        assert_eq!(eff.hvac_heating_runtime_fraction, Some(1.0));
        assert!(eff.hvac_heating_cop.is_none());
    }

    /// Standby draw (positive electric, zero delivered thermal) reports a
    /// zero runtime fraction and no COP or EER, even with both guard
    /// thresholds disabled: zero activity can never produce a COP.
    #[test]
    fn standby_only_draw_reports_zero_runtime_and_no_cop() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config_with_guards(0.0, 0.0));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![0.5, 0.6]),
                ("HVAC Heating End Use Electric Power (kW)", vec![0.1, 0.1]),
                ("HVAC Heating Delivered (W)", vec![0.0, 0.0]),
                ("HVAC Cooling End Use Electric Power (kW)", vec![0.2, 0.3]),
                ("HVAC Cooling Delivered (W)", vec![0.0, 0.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        let eff = &metrics.metrics.efficiency;
        assert_eq!(eff.hvac_heating_runtime_fraction, Some(0.0));
        assert_eq!(eff.hvac_heating_cop, None);
        assert_eq!(eff.hvac_cooling_runtime_fraction, Some(0.0));
        assert_eq!(eff.hvac_cooling_cop, None);
        assert_eq!(eff.hvac_cooling_seasonal_eer, None);
    }

    /// Sub-nanowatt dust and null or non-finite delivered cells are not
    /// active steps: the runtime fraction stays zero and the COP stays
    /// `None`, so floating-point cancellation noise cannot fabricate a
    /// season.
    #[test]
    fn sub_nanowatt_dust_and_null_delivered_cells_are_not_active_steps() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config_with_guards(0.0, 0.0));
        accumulate_row_opt(
            &mut calc,
            &[Some(0.5), Some(0.1), Some(1e-12), Some(0.2), Some(1e-12)],
        )
        .unwrap();
        accumulate_row_opt(&mut calc, &[Some(0.5), Some(0.1), None, Some(0.2), None]).unwrap();
        accumulate_row_opt(
            &mut calc,
            &[
                Some(0.5),
                Some(0.1),
                Some(f64::NAN),
                Some(0.2),
                Some(f64::NAN),
            ],
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        let eff = &metrics.metrics.efficiency;
        assert_eq!(eff.hvac_heating_runtime_fraction, Some(0.0));
        assert_eq!(eff.hvac_heating_cop, None);
        assert_eq!(eff.hvac_cooling_runtime_fraction, Some(0.0));
        assert_eq!(eff.hvac_cooling_cop, None);
        assert_eq!(eff.hvac_cooling_seasonal_eer, None);
    }

    /// A season with enough delivered energy but too small a runtime
    /// fraction is suppressed, and the exact fraction is still reported so
    /// a consumer can see why.
    #[test]
    fn cop_suppressed_below_runtime_fraction_with_delivered_energy() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        // 200 rows, one active: runtime 0.005 < 0.01, but 10000 W over one
        // hour is 3.6e7 J, above the 3.6e6 J delivered guard.
        let mut total = vec![0.5; 200];
        let mut kw = vec![0.0; 200];
        let mut delivered = vec![0.0; 200];
        total[0] = 2.0;
        kw[0] = 2.0;
        delivered[0] = 10_000.0;
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, total),
                ("HVAC Cooling End Use Electric Power (kW)", kw),
                ("HVAC Cooling Delivered (W)", delivered),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        let eff = &metrics.metrics.efficiency;
        assert_eq!(eff.hvac_cooling_runtime_fraction, Some(1.0 / 200.0));
        assert_eq!(eff.hvac_cooling_cop, None);
        assert_eq!(eff.hvac_cooling_seasonal_eer, None);
    }

    /// A season with full runtime but too little delivered energy is
    /// suppressed, and the exact fraction is still reported.
    #[test]
    fn cop_suppressed_below_delivered_energy_with_full_runtime() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        // 4 rows all active: runtime 1.0, but 100 W over one hour is
        // 3.6e5 J per row (1.44e6 J total), below the 3.6e6 J delivered guard.
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![0.5; 4]),
                ("HVAC Cooling End Use Electric Power (kW)", vec![10.0; 4]),
                ("HVAC Cooling Delivered (W)", vec![100.0; 4]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        let eff = &metrics.metrics.efficiency;
        assert_eq!(eff.hvac_cooling_runtime_fraction, Some(1.0));
        assert_eq!(eff.hvac_cooling_cop, None);
        assert_eq!(eff.hvac_cooling_seasonal_eer, None);
    }

    /// A season above both guards reports the runtime fraction, the
    /// thermal-over-electric COP, and the seasonal EER scaled by
    /// `BTU_PER_HR_PER_W`.
    #[test]
    fn cop_and_seasonal_eer_reported_above_both_guards() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0; 4]),
                ("HVAC Cooling End Use Electric Power (kW)", vec![2.0; 4]),
                ("HVAC Cooling Delivered (W)", vec![-10_000.0; 4]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        let eff = &metrics.metrics.efficiency;
        assert_eq!(eff.hvac_cooling_runtime_fraction, Some(1.0));
        let cop = eff.hvac_cooling_cop.expect("cooling COP is reported");
        assert!(
            (cop - 5.0).abs() < 1e-12,
            "cooling COP should be 5.0, got {cop}"
        );
        let eer = eff
            .hvac_cooling_seasonal_eer
            .expect("seasonal EER is reported");
        assert!(
            (eer - 5.0 * BTU_PER_HR_PER_W).abs() < 1e-9,
            "seasonal EER should be 5.0 BTU/Wh, got {eer}"
        );
        assert_eq!(eff.hvac_heating_cop, None);
        assert_eq!(eff.hvac_heating_runtime_fraction, None);
    }

    /// Disabled thresholds unlock a COP for a low-load active season the
    /// default guards suppress; the exact runtime fraction is reported on
    /// both sides.
    #[test]
    fn custom_guard_thresholds_unlock_low_load_active_cop() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let build_rows = || {
            let mut total = vec![0.5; 200];
            let mut kw = vec![0.0; 200];
            let mut delivered = vec![0.0; 200];
            total[0] = 0.5;
            kw[0] = 0.01;
            delivered[0] = 100.0;
            build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, total),
                ("HVAC Cooling End Use Electric Power (kW)", kw),
                ("HVAC Cooling Delivered (W)", delivered),
            ])
        };

        let mut disabled = calc_for(&schema, 3600, &test_config_with_guards(0.0, 0.0));
        accumulate(&mut disabled, &build_rows()).unwrap();
        let disabled_eff = disabled.finish().unwrap().metrics.efficiency;
        assert_eq!(
            disabled_eff.hvac_cooling_runtime_fraction,
            Some(1.0 / 200.0)
        );
        assert_eq!(disabled_eff.hvac_cooling_cop, Some(10.0));

        // Both thresholds are inclusive: this season sits exactly on the
        // custom runtime and delivered-energy bounds.
        let mut at_thresholds = calc_for(
            &schema,
            3600,
            &test_config_with_guards(1.0 / 200.0, 100.0 * 3600.0),
        );
        accumulate(&mut at_thresholds, &build_rows()).unwrap();
        let at_thresholds_eff = at_thresholds.finish().unwrap().metrics.efficiency;
        assert_eq!(
            at_thresholds_eff.hvac_cooling_runtime_fraction,
            Some(1.0 / 200.0)
        );
        assert_eq!(at_thresholds_eff.hvac_cooling_cop, Some(10.0));

        let mut default = calc_for(&schema, 3600, &test_config(None));
        accumulate(&mut default, &build_rows()).unwrap();
        let default_eff = default.finish().unwrap().metrics.efficiency;
        assert_eq!(default_eff.hvac_cooling_runtime_fraction, Some(1.0 / 200.0));
        assert_eq!(default_eff.hvac_cooling_cop, None);
    }

    /// A surface without the delivered column or without the HVAC end-use
    /// electric column has no runtime fraction and no COP: the metric
    /// reports its own absence, not a zero.
    #[test]
    fn runtime_fraction_none_without_delivered_or_electric_column() {
        let no_delivered = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Cooling End Use Electric Power (kW)",
        ]);
        let mut calc = calc_for(&no_delivered, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0]),
                ("HVAC Cooling End Use Electric Power (kW)", vec![2.0]),
            ]),
        )
        .unwrap();
        let eff = calc.finish().unwrap().metrics.efficiency;
        assert_eq!(eff.hvac_cooling_runtime_fraction, None);
        assert_eq!(eff.hvac_cooling_cop, None);

        let no_plant =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "HVAC Cooling Delivered (W)"]);
        let mut calc = calc_for(&no_plant, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0]),
                ("HVAC Cooling Delivered (W)", vec![-10_000.0]),
            ]),
        )
        .unwrap();
        let eff = calc.finish().unwrap().metrics.efficiency;
        assert_eq!(eff.hvac_cooling_runtime_fraction, None);
        assert_eq!(eff.hvac_cooling_cop, None);
    }

    /// A zero-row run reports no runtime fraction and no COP for either
    /// side.
    #[test]
    fn zero_row_run_reports_no_runtime_or_cop() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let calc = calc_for(&schema, 3600, &test_config(None));
        let metrics = calc.finish().unwrap();
        let eff = &metrics.metrics.efficiency;
        assert_eq!(eff.hvac_heating_runtime_fraction, None);
        assert_eq!(eff.hvac_heating_cop, None);
        assert_eq!(eff.hvac_cooling_runtime_fraction, None);
        assert_eq!(eff.hvac_cooling_cop, None);
        assert_eq!(eff.hvac_cooling_seasonal_eer, None);
    }

    /// A checkpoint written mid-run restores the active-step counters, so
    /// the resumed calculator finishes to runtime fractions, COP, and EER
    /// bitwise equal to the continuous run's.
    #[test]
    fn metrics_snapshot_restores_active_steps_and_seasonal_efficiency_bitwise() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
            "HVAC Cooling End Use Electric Power (kW)",
            "HVAC Cooling Delivered (W)",
        ]);
        let config = test_config(None);
        let mut continuous = calc_for(&schema, 900, &config);
        let mut interrupted = calc_for(&schema, 900, &config);

        let pre = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![2.0; 5]),
            (
                "HVAC Heating End Use Electric Power (kW)",
                vec![2.0, 2.0, 2.0, 0.0, 0.0],
            ),
            (
                "HVAC Heating Delivered (W)",
                vec![10_000.0, 10_000.0, 10_000.0, 0.0, 0.0],
            ),
            (
                "HVAC Cooling End Use Electric Power (kW)",
                vec![0.0, 0.0, 0.0, 2.0, 2.0],
            ),
            (
                "HVAC Cooling Delivered (W)",
                vec![0.0, 0.0, 0.0, -8_000.0, -8_000.0],
            ),
        ]);
        accumulate(&mut continuous, &pre).unwrap();

        let snapshot = continuous.snapshot();
        assert_eq!(snapshot.accumulators.hvac_heating_active_steps, 3);
        assert_eq!(snapshot.accumulators.hvac_cooling_active_steps, 2);
        let json = serde_json::to_string(&snapshot).expect("serialize the snapshot");
        let decoded: MetricsSnapshot = serde_json::from_str(&json).expect("decode the snapshot");
        interrupted
            .apply_snapshot(&decoded)
            .expect("the snapshot applies");

        let post = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![2.0; 4]),
            (
                "HVAC Heating End Use Electric Power (kW)",
                vec![2.0, 0.0, 0.0, 0.0],
            ),
            ("HVAC Heating Delivered (W)", vec![10_000.0, 0.0, 0.0, 0.0]),
            (
                "HVAC Cooling End Use Electric Power (kW)",
                vec![0.0, 2.0, 2.0, 2.0],
            ),
            (
                "HVAC Cooling Delivered (W)",
                vec![0.0, -8_000.0, -8_000.0, -8_000.0],
            ),
        ]);
        accumulate(&mut continuous, &post).unwrap();
        accumulate(&mut interrupted, &post).unwrap();

        let a = continuous.finish().expect("finish");
        let b = interrupted.finish().expect("finish");
        let eff = &a.metrics.efficiency;
        assert!(eff.hvac_heating_cop.is_some());
        assert!(eff.hvac_cooling_cop.is_some());
        assert!(eff.hvac_cooling_seasonal_eer.is_some());
        assert_eq!(
            serde_json::to_string(&a).expect("encode"),
            serde_json::to_string(&b).expect("encode"),
            "the resumed accumulator's seasonal efficiency is bitwise the continuous run's"
        );
    }

    /// A checkpoint whose active-step count exceeds its row count is
    /// refused before any state changes, so a resumed run cannot report a
    /// runtime fraction above 1.0.
    #[test]
    fn metrics_snapshot_rejects_out_of_range_active_steps_atomically() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
        ]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![2.0, 2.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![2.0, 0.0]),
                ("HVAC Heating Delivered (W)", vec![10_000.0, 0.0]),
            ]),
        )
        .unwrap();
        let snapshot = source.snapshot();
        let too_many = snapshot.accumulators.total_row_count + 1;
        for corrupt_cooling in [false, true] {
            let mut bad = snapshot.clone();
            let active_steps = if corrupt_cooling {
                &mut bad.accumulators.hvac_cooling_active_steps
            } else {
                &mut bad.accumulators.hvac_heating_active_steps
            };
            *active_steps = too_many;
            assert_snapshot_refused(&mut source, &bad, "active-step counts");
        }
    }

    #[test]
    fn battery_round_trip_efficiency_computed() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Battery End Use Electric Power (kW)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // 10 kWh in, 9 kWh out → 90% round trip
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![10.0, -9.0]),
                ("Battery End Use Electric Power (kW)", vec![10.0, -9.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let rte = metrics
            .metrics
            .efficiency
            .battery_round_trip_efficiency
            .expect("RTE should be present");
        assert!((rte - 0.9).abs() < 1e-9, "RTE should be 0.9, got {rte}");
    }

    #[test]
    fn ventilation_accumulates_forced_and_natural() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Forced Ventilation Heat Gain - Indoor (W)",
            "Natural Ventilation Heat Gain - Indoor (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // 500 W forced + 300 W natural = 800 W → 800 Wh → 0.8 kWh for 1 hour
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0]),
                ("Forced Ventilation Heat Gain - Indoor (W)", vec![500.0]),
                ("Natural Ventilation Heat Gain - Indoor (W)", vec![300.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let loads = metrics
            .metrics
            .envelope_loads_kwh
            .expect("envelope loads present");
        assert!(
            (loads.ventilation_kwh - 0.8).abs() < 1e-9,
            "ventilation should be 0.8 kWh, got {}",
            loads.ventilation_kwh
        );
    }

    #[test]
    fn envelope_loads_include_all_components() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Window Transmitted Solar Gain (W)",
            "Opaque Surface Heat Gain - Indoor (W)",
            "Window Heat Gain - Indoor (W)",
            "Internal Mass Heat Gain - Indoor (W)",
            "Interior LWR Exchange - Indoor (W)",
            "Infiltration Heat Gain - Indoor (W)",
            "Forced Ventilation Heat Gain - Indoor (W)",
            "Internal Heat Gain - Indoor (W)",
            "Duct Loss Heat Gain - Indoor (W)",
            "HVAC Heating Delivered (W)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0]),
                ("Window Transmitted Solar Gain (W)", vec![1000.0]),
                ("Opaque Surface Heat Gain - Indoor (W)", vec![200.0]),
                ("Window Heat Gain - Indoor (W)", vec![150.0]),
                ("Internal Mass Heat Gain - Indoor (W)", vec![25.0]),
                ("Interior LWR Exchange - Indoor (W)", vec![50.0]),
                ("Infiltration Heat Gain - Indoor (W)", vec![-100.0]),
                ("Forced Ventilation Heat Gain - Indoor (W)", vec![-50.0]),
                ("Internal Heat Gain - Indoor (W)", vec![300.0]),
                ("Duct Loss Heat Gain - Indoor (W)", vec![75.0]),
                ("HVAC Heating Delivered (W)", vec![5000.0]),
                ("HVAC Cooling Delivered (W)", vec![-3000.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        let loads = metrics
            .metrics
            .envelope_loads_kwh
            .expect("envelope loads present");

        assert!((loads.window_solar_kwh - 1.0).abs() < 1e-9);
        assert!((loads.opaque_conduction_kwh - 0.2).abs() < 1e-9);
        assert!((loads.window_conduction_kwh - 0.15).abs() < 1e-9);
        assert!((loads.internal_mass_kwh - 0.025).abs() < 1e-9);
        assert!((loads.interior_lwr_kwh - 0.05).abs() < 1e-9);
        assert!((loads.infiltration_kwh - (-0.1)).abs() < 1e-9);
        assert!((loads.ventilation_kwh - (-0.05)).abs() < 1e-9);
        assert!((loads.internal_gains_kwh - 0.3).abs() < 1e-9);
        assert!((loads.duct_loss_kwh - 0.075).abs() < 1e-9);
        assert!((loads.hvac_heating_kwh - 5.0).abs() < 1e-9);
        assert!((loads.hvac_cooling_kwh - (-3.0)).abs() < 1e-9);
    }

    #[test]
    fn envelope_loads_none_without_any_envelope_columns() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![1.0])]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        assert!(metrics.metrics.envelope_loads_kwh.is_none());
    }

    // ── End‑use aggregate column tests ─────────────────────────────────

    /// Aggregate columns are discovered with EndUse keys, per-equipment
    /// columns are skipped. Verifies that `discover_end_use_slots` correctly
    /// maps aggregate column display names back to EndUse category strings.
    #[test]
    fn discover_end_use_columns_maps_aggregate_not_per_equipment() {
        // Schema with both per-equipment and aggregate columns.
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "ASHP Heater Electric Power (kW)",
            "Gas Furnace Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
            "Battery End Use Electric Power (kW)",
        ]);
        let calc = calc_for(&schema, 3600, &test_config(None));
        let metrics = calc.finish().unwrap();

        // energy_by_end_use should have "hvac_heating" and "battery" keys
        // (from aggregate columns), NOT "ASHP Heater" or "Gas Furnace"
        // (from per-equipment columns).
        assert!(
            metrics
                .total_energy_kwh
                .per_end_use
                .contains_key("hvac_heating"),
            "per_end_use must contain key 'hvac_heating' from aggregate column"
        );
        assert!(
            metrics.total_energy_kwh.per_end_use.contains_key("battery"),
            "per_end_use must contain key 'battery' from aggregate column"
        );
        assert!(
            !metrics
                .total_energy_kwh
                .per_end_use
                .contains_key("ASHP Heater"),
            "per_end_use must NOT contain per-equipment key 'ASHP Heater'"
        );
        assert!(
            !metrics
                .total_energy_kwh
                .per_end_use
                .contains_key("Gas Furnace"),
            "per_end_use must NOT contain per-equipment key 'Gas Furnace'"
        );
    }

    /// Multiple HVAC_HEATING equipment power contributions are accumulated
    /// under the same `"hvac_heating"` end-use key.
    #[test]
    fn energy_by_end_use_aggregates_multiple_hvac_heating_equipment() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        // Simulate two hours at constant 3 kW
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![3.0, 3.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![3.0, 3.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        assert!(
            metrics.total_energy_kwh.per_end_use["hvac_heating"] > 0.0,
            "hvac_heating energy must be non-zero"
        );
        assert!(
            (metrics.total_energy_kwh.per_end_use["hvac_heating"] - 6.0).abs() < 1e-9,
            "hvac_heating energy must equal 3 kW × 2 h = 6 kWh"
        );
    }

    /// HVAC heating electric energy is populated when the aggregate column
    /// has positive values. Regression test for the hvac_heating_kw_idx
    /// resolution and hvac_heating_electric_j accumulation.
    #[test]
    fn hvac_heating_electric_wh_populated_from_aggregate_column() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![3.0, 3.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![2.0, 2.5]),
                ("HVAC Heating Delivered (W)", vec![6000.0, 7000.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();
        // hvac_heating_cop requires hvac_heating_electric_j > 0
        assert!(
            metrics.efficiency.hvac_heating_cop.is_some(),
            "hvac_heating_cop must be Some when HVAC Heating electric power > 0; \
             hvac_heating_kw_idx resolution failed"
        );
        assert!(
            metrics.efficiency.hvac_heating_cop.unwrap() > 0.0,
            "hvac_heating_cop must be > 0"
        );
    }

    // ── Equipment-count derivation from names ──────────────────────────

    fn names_of(schema: &Schema) -> Vec<String> {
        schema.fields().iter().map(|f| f.name().clone()).collect()
    }

    /// `equipment_end_uses_have` detects HVAC equipment in the catalogue's
    /// typed end-use table whose power column the producer surface
    /// carries, and returns false when none is present.
    #[test]
    fn equipment_end_uses_have_detects_hvac_columns() {
        let hvac_names = names_of(&schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "ASHP Heater Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
        ]));
        let hvac_table = vec![("ASHP Heater".to_string(), hares_types::EndUse::HVAC_HEATING)];
        assert!(
            equipment_end_uses_have(&hvac_table, &hvac_names, &hares_types::EndUse::HVAC_HEATING),
            "must detect ASHP Heater as HVAC_HEATING equipment"
        );

        // Battery is not HVAC.
        let battery_names = names_of(&schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Battery End Use Electric Power (kW)",
        ]));
        let battery_table = vec![("Battery".to_string(), hares_types::EndUse::BATTERY)];
        assert!(
            !equipment_end_uses_have(
                &battery_table,
                &battery_names,
                &hares_types::EndUse::HVAC_HEATING
            ),
            "must NOT detect Battery as HVAC_HEATING equipment"
        );
        assert!(
            !equipment_end_uses_have(
                &battery_table,
                &battery_names,
                &hares_types::EndUse::HVAC_COOLING
            ),
            "must NOT detect Battery as HVAC_COOLING equipment"
        );

        // An empty table has no equipment for any end use.
        let empty: Vec<(String, hares_types::EndUse)> = Vec::new();
        assert!(
            !equipment_end_uses_have(&empty, &hvac_names, &hares_types::EndUse::HVAC_HEATING),
            "an equipment-free table must not report HVAC equipment"
        );

        // A table entry whose power column the surface does not carry
        // (the equipment did not reach the union schema) is not detected.
        let absent_names = names_of(&schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]));
        assert!(
            !equipment_end_uses_have(
                &hvac_table,
                &absent_names,
                &hares_types::EndUse::HVAC_HEATING
            ),
            "equipment whose power column the surface omits is not detected"
        );
    }

    /// The typed table carries instance-qualified names as they are: the
    /// instance-qualified columns are the equipment's own, with no name
    /// prefix or qualifier ever parsed.
    #[test]
    fn equipment_end_uses_have_detects_instance_qualified_equipment() {
        let names = names_of(&schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "ASHP Heater #1 Electric Power (kW)",
            "ASHP Heater #2 Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
        ]));
        let table = vec![
            (
                "ASHP Heater #1".to_string(),
                hares_types::EndUse::HVAC_HEATING,
            ),
            (
                "ASHP Heater #2".to_string(),
                hares_types::EndUse::HVAC_HEATING,
            ),
        ];
        assert!(
            equipment_end_uses_have(&table, &names, &hares_types::EndUse::HVAC_HEATING),
            "must detect the instance-qualified ASHP Heater columns as HVAC_HEATING equipment"
        );
    }

    /// `compute_equipment_counts` counts the typed table's equipment whose
    /// power column the producer surface carries, grouped by the declared
    /// end use; the aggregate columns are nobody's equipment and nothing
    /// is counted by a name string.
    #[test]
    #[cfg(feature = "observe")]
    fn compute_equipment_counts_counts_declared_equipment() {
        let names = names_of(&schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "ASHP Heater Electric Power (kW)",
            "Gas Furnace Electric Power (kW)",
            "Battery Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
            "Battery End Use Electric Power (kW)",
        ]));
        let table = vec![
            ("ASHP Heater".to_string(), hares_types::EndUse::HVAC_HEATING),
            ("Gas Furnace".to_string(), hares_types::EndUse::HVAC_HEATING),
            ("Battery".to_string(), hares_types::EndUse::BATTERY),
        ];
        let counts = compute_equipment_counts(&table, &names);
        assert_eq!(
            counts.get("hvac_heating"),
            Some(&2),
            "must count ASHP Heater + Gas Furnace = 2 HVAC_HEATING equipment"
        );
        assert_eq!(
            counts.get("battery"),
            Some(&1),
            "must count 1 Battery equipment; the Battery aggregate column is nobody's equipment"
        );
        // Nothing is counted by its name string: the aggregate columns
        // ("HVAC Heating", "Battery" prefixes) contribute no counts, and
        // no OTHER bucket appears.
        assert!(
            !counts.contains_key("other"),
            "no name string may classify into OTHER: got keys {:?}",
            counts.keys().collect::<Vec<_>>()
        );
    }

    /// `MetricsInputPlan::build` populates `end_use_equipment_counts` from
    /// the typed table so observer diagnostics report non-zero equipment
    /// counts.
    #[test]
    #[cfg(feature = "observe")]
    fn metrics_plan_build_populates_equipment_counts() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "ASHP Heater Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let table = vec![("ASHP Heater".to_string(), hares_types::EndUse::HVAC_HEATING)];
        let plan = plan_for_with_equipment(&schema, &test_config(None), &table);
        assert!(
            !plan.end_use_equipment_counts.is_empty(),
            "end_use_equipment_counts must be populated from the typed table"
        );
        assert_eq!(
            plan.end_use_equipment_counts.get("hvac_heating"),
            Some(&1),
            "must count 1 HVAC_HEATING equipment"
        );
    }

    // ── Non-finite value tests ─────────────────────────────────────

    #[test]
    fn row_view_reads_non_finite_as_non_finite() {
        let row = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
        let view = RowView {
            row: &row,
            validity: None,
        };
        for slot in 0..row.len() {
            assert_eq!(view.slot(slot), SlotValue::NonFinite);
            assert_eq!(view.finite(slot), None);
        }
    }

    #[test]
    fn row_view_reads_a_finite_value() {
        let row = [42.0];
        let view = RowView {
            row: &row,
            validity: None,
        };
        assert_eq!(view.slot(0), SlotValue::Finite(42.0));
        assert_eq!(view.finite(0), Some(42.0));
    }

    /// A clear validity bit reads as null regardless of the value buffer's
    /// zero, and a set bit on a non-finite value reads as non-finite: the
    /// three states a raw `f64` cannot carry.
    #[test]
    fn row_view_distinguishes_null_from_non_finite() {
        let row = [0.0, f64::NAN, 3.5];
        let validity = [0b101u64];
        let view = RowView {
            row: &row,
            validity: Some(&validity),
        };
        assert_eq!(view.slot(0), SlotValue::Finite(0.0));
        assert_eq!(view.slot(1), SlotValue::Null);
        assert_eq!(view.slot(2), SlotValue::Finite(3.5));
    }

    #[test]
    fn accumulate_ignores_nan_timestep() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // Row 0: NaN → skipped. Rows 1-2: valid → accumulated.
        accumulate(
            &mut calc,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![f64::NAN, 1.0, 3.0])]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert!(
            !metrics.total_energy_kwh.net_energy_kwh.is_nan(),
            "accumulated total must not be NaN"
        );
        // timestep_h = 1.0, so total = 1.0 + 3.0 = 4.0
        assert!(
            (metrics.total_energy_kwh.net_energy_kwh - 4.0).abs() < 1e-9,
            "total should be 4.0 kWh, got {}",
            metrics.total_energy_kwh.net_energy_kwh
        );
        assert_eq!(
            metrics.nan_step_count, 1,
            "nan_step_count should be 1, got {}",
            metrics.nan_step_count
        );
        assert_eq!(
            metrics.metrics_reliability,
            Reliability::Degraded,
            "metrics_reliability should be Degraded when NaN was detected"
        );
    }

    #[test]
    fn nan_in_power_does_not_poison_envelope() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating Delivered (W)",
            "HVAC Cooling Delivered (W)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // NaN in total electric power; HVAC columns are valid.
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![f64::NAN, 1.0]),
                ("HVAC Heating Delivered (W)", vec![5000.0, 5000.0]),
                ("HVAC Cooling Delivered (W)", vec![-3000.0, -3000.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let loads = metrics
            .metrics
            .envelope_loads_kwh
            .expect("envelope loads present");
        assert!(
            !loads.hvac_heating_kwh.is_nan(),
            "envelope hvac_heating_kwh must not be NaN"
        );
        assert!(
            !loads.hvac_cooling_kwh.is_nan(),
            "envelope hvac_cooling_kwh must not be NaN"
        );
        // Both rows have valid HVAC data → 2 × 5000 Wh = 10000 Wh = 10 kWh
        assert!(
            (loads.hvac_heating_kwh - 10.0).abs() < 1e-9,
            "hvac heating should be 10.0 kWh, got {}",
            loads.hvac_heating_kwh
        );
        assert!(
            (loads.hvac_cooling_kwh - (-6.0)).abs() < 1e-9,
            "hvac cooling should be -6.0 kWh, got {}",
            loads.hvac_cooling_kwh
        );
    }

    #[test]
    fn nan_power_increments_counter_and_keeps_accumulators_finite() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "Battery End Use Electric Power (kW)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // Row 0: NaN in total, valid elsewhere
        // Row 1: all valid
        // Row 2: NaN in battery, valid elsewhere
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![f64::NAN, 2.0, 2.0]),
                (
                    "HVAC Heating End Use Electric Power (kW)",
                    vec![1.0, 1.0, 1.0],
                ),
                (
                    "Battery End Use Electric Power (kW)",
                    vec![1.0, 1.0, f64::NAN],
                ),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        // Total: row 0 skipped, rows 1+2 valid = 4 kWh
        assert!(
            metrics.total_energy_kwh.net_energy_kwh.is_finite(),
            "total_energy must be finite"
        );
        assert!(
            (metrics.total_energy_kwh.net_energy_kwh - 4.0).abs() < 1e-9,
            "total should be 4.0 kWh, got {}",
            metrics.total_energy_kwh.net_energy_kwh
        );

        // End-use: hvac_heating: all 3 rows valid = 3 kWh
        let hvac = metrics.total_energy_kwh.per_end_use["hvac_heating"];
        assert!((hvac - 3.0).abs() < 1e-9, "hvac_heating should be 3.0 kWh");

        // Battery: row 2 NaN → skipped, rows 0+1 valid = 2 kWh
        let battery = metrics.total_energy_kwh.per_end_use["battery"];
        assert!((battery - 2.0).abs() < 1e-9, "battery should be 2.0 kWh");

        // counter: 1 NaN in total + 1 NaN in battery = 2
        assert_eq!(metrics.nan_step_count, 2);
    }

    #[test]
    fn inf_values_are_skipped_and_counted() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Cooling End Use Electric Power (kW)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // Three rows: +Inf, valid, -Inf
        accumulate(
            &mut calc,
            &build_batch(vec![
                (
                    TOTAL_ELECTRIC_POWER_KW,
                    vec![f64::INFINITY, 5.0, f64::NEG_INFINITY],
                ),
                (
                    "HVAC Cooling End Use Electric Power (kW)",
                    vec![2.0, 2.0, 2.0],
                ),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        // Total: only row 1 accumulated = 5 kWh
        assert!(
            metrics.total_energy_kwh.net_energy_kwh.is_finite(),
            "total_energy must be finite"
        );
        assert!(
            (metrics.total_energy_kwh.net_energy_kwh - 5.0).abs() < 1e-9,
            "total should be 5.0 kWh, got {}",
            metrics.total_energy_kwh.net_energy_kwh
        );

        // HVAC cooling: all 3 rows valid = 6 kWh
        let cooling = metrics.total_energy_kwh.per_end_use["hvac_cooling"];
        assert!((cooling - 6.0).abs() < 1e-9);

        // 2 Inf values in total column
        assert_eq!(metrics.nan_step_count, 2);
    }

    #[test]
    fn mixed_finite_and_non_finite_sets_reliability_degraded() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // Mixed: some finite, some NaN, some Inf
        accumulate(
            &mut calc,
            &build_batch(vec![
                (
                    TOTAL_ELECTRIC_POWER_KW,
                    vec![10.0, f64::NAN, 20.0, f64::INFINITY, 30.0],
                ),
                (
                    "HVAC Heating End Use Electric Power (kW)",
                    vec![5.0, 5.0, f64::NAN, 5.0, 5.0],
                ),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        // Total: 10 + 20 + 30 = 60 kWh (NaN and Inf skipped)
        assert!((metrics.total_energy_kwh.net_energy_kwh - 60.0).abs() < 1e-9);

        // End use: rows 0,1,3,4 valid (row 2 skipped) = 20 kWh
        let hvac = metrics.total_energy_kwh.per_end_use["hvac_heating"];
        assert!((hvac - 20.0).abs() < 1e-9);

        // nan_step_count: 1 NaN + 1 Inf in total + 1 NaN in hvac = 3
        assert_eq!(
            metrics.nan_step_count, 3,
            "expected 3 non-finite skips, got {}",
            metrics.nan_step_count
        );

        // Reliability must be Degraded
        assert_eq!(
            metrics.metrics_reliability,
            Reliability::Degraded,
            "metrics_reliability should be Degraded when non-finite values were skipped"
        );
        assert!(!metrics.metrics_reliability.is_reliable());
    }

    #[test]
    fn all_finite_values_produces_reliable_metrics() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![1.0, 2.0, 3.0])]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.nan_step_count, 0);
        assert_eq!(metrics.metrics_reliability, Reliability::Reliable);
        assert!(metrics.metrics_reliability.is_reliable());
    }

    #[test]
    fn null_total_and_end_use_power_degrade_reliability_while_null_setpoints_stay_reliable() {
        // Null total-power and null end-use cells skip that step's energy and
        // degrade reliability, matching a written-NaN power control, while an
        // unwritten runtime setpoint remains a valid fallback (Reliable).
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            RUNTIME_HEATING_SETPOINT_COL,
        ]);

        // Unwritten total power degrades reliability.
        let mut null_total_calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(
            &mut null_total_calc,
            &[None, Some(1.0), Some(21.0), Some(21.0), None],
        )
        .unwrap();
        accumulate_row_opt(
            &mut null_total_calc,
            &[Some(2.0), Some(1.0), Some(21.0), Some(21.0), None],
        )
        .unwrap();
        let null_total = null_total_calc.finish().unwrap();
        assert!((null_total.total_energy_kwh.net_energy_kwh - 2.0).abs() < 1e-9);
        assert!((null_total.simulation_duration_hours - 2.0).abs() < 1e-9);
        assert_eq!(null_total.nan_step_count, 1);
        assert_eq!(null_total.metrics_reliability, Reliability::Degraded);
        assert_eq!(
            null_total.rows_with_partial_setpoint_data_fraction,
            Some(0.0)
        );

        // Written-NaN control on total power matches the null case.
        let mut nan_total_calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(
            &mut nan_total_calc,
            &[Some(f64::NAN), Some(1.0), Some(21.0), Some(21.0), None],
        )
        .unwrap();
        accumulate_row_opt(
            &mut nan_total_calc,
            &[Some(2.0), Some(1.0), Some(21.0), Some(21.0), None],
        )
        .unwrap();
        let nan_total = nan_total_calc.finish().unwrap();
        assert_eq!(
            null_total.total_energy_kwh.net_energy_kwh.to_bits(),
            nan_total.total_energy_kwh.net_energy_kwh.to_bits()
        );
        assert_eq!(nan_total.nan_step_count, 1);
        assert_eq!(nan_total.metrics_reliability, Reliability::Degraded);

        // Unwritten end-use power degrades reliability without altering total energy.
        let mut null_end_use_calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(
            &mut null_end_use_calc,
            &[Some(3.0), None, Some(21.0), Some(21.0), None],
        )
        .unwrap();
        accumulate_row_opt(
            &mut null_end_use_calc,
            &[Some(3.0), Some(1.5), Some(21.0), Some(21.0), None],
        )
        .unwrap();
        let null_end_use = null_end_use_calc.finish().unwrap();
        assert!((null_end_use.total_energy_kwh.net_energy_kwh - 6.0).abs() < 1e-9);
        assert!((null_end_use.total_energy_kwh.per_end_use["hvac_heating"] - 1.5).abs() < 1e-9);
        assert_eq!(null_end_use.nan_step_count, 1);
        assert_eq!(null_end_use.metrics_reliability, Reliability::Degraded);

        // Null runtime setpoint with valid power stays Reliable and non-partial.
        let mut null_sp_calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(
            &mut null_sp_calc,
            &[Some(2.0), Some(1.0), Some(21.0), Some(21.0), None],
        )
        .unwrap();
        let null_sp = null_sp_calc.finish().unwrap();
        assert_eq!(null_sp.nan_step_count, 0);
        assert_eq!(null_sp.metrics_reliability, Reliability::Reliable);
        assert_eq!(null_sp.rows_with_partial_setpoint_data_fraction, Some(0.0));
        assert_eq!(null_sp.comfort_hours, Some(1.0));
    }

    // ── Setpoint resolution and partial-data tests ─────────────────────

    /// The energy accumulators are independent of partial setpoint data: a
    /// non-finite setpoint never suppresses envelope, HVAC thermal, or
    /// battery accumulation, and the resolvable axis still scores the step.
    #[test]
    fn energy_accumulators_are_independent_of_partial_setpoint_data() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Window Transmitted Solar Gain (W)",
            "Infiltration Heat Gain - Indoor (W)",
            "HVAC Heating Delivered (W)",
            "Battery End Use Electric Power (kW)",
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        // Heating partial (non-finite), cooling finite: the cooling axis
        // still scores the 21.5 C step inside its 23.5 C bound.
        accumulate_row_opt(
            &mut calc,
            &[
                Some(1.0),
                Some(1000.0),
                Some(200.0),
                Some(4000.0),
                Some(10.0),
                Some(21.5),
                Some(f64::NAN),
                Some(23.0),
            ],
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let loads = metrics
            .metrics
            .envelope_loads_kwh
            .as_ref()
            .expect("envelope loads present");
        assert!((loads.window_solar_kwh - 1.0).abs() < 1e-9);
        assert!((loads.infiltration_kwh - 0.2).abs() < 1e-9);
        assert!((loads.hvac_heating_kwh - 4.0).abs() < 1e-9);
        assert_eq!(metrics.efficiency.battery_round_trip_efficiency, Some(0.0));
        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(0.0));
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(1.0));
    }

    /// A non-finite runtime setpoint marks the row partial and leaves that
    /// axis unresolved: it never falls back to the scheduled tier. Here the
    /// scheduled heating value would put the 19 C step below its 20.5 C
    /// bound, but the non-finite runtime keeps heating unresolved, so only
    /// the cooling axis scores it.
    #[test]
    fn partial_runtime_setpoint_does_not_fall_back_to_the_scheduled_tier() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            RUNTIME_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(
            &mut calc,
            &[
                Some(1.0),
                Some(19.0),
                Some(21.0),
                Some(f64::NAN),
                Some(23.0),
            ],
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(0.0));
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(1.0));
    }

    /// A null runtime setpoint falls back to the scheduled tier: the
    /// scheduled heating bound scores each step.
    #[test]
    fn null_runtime_setpoint_falls_back_to_the_scheduled_tier() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            RUNTIME_HEATING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(&mut calc, &[Some(1.0), Some(21.5), Some(21.0), None]).unwrap();
        accumulate_row_opt(&mut calc, &[Some(1.0), Some(19.0), Some(21.0), None]).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(1.0));
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
    }

    /// A valid `0.0 C` runtime setpoint is a real bound, not an inactive
    /// one: it wins over the scheduled tier. A 10 C step is below the
    /// scheduled 21 C heating bound but above the 0 C runtime bound.
    #[test]
    fn a_valid_zero_runtime_setpoint_wins_over_the_scheduled_tier() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            RUNTIME_HEATING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(&mut calc, &[Some(1.0), Some(10.0), Some(21.0), Some(0.0)]).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(0.0));
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
    }

    /// A disabled sentinel disables its axis without marking the row
    /// partial. An all-disabled run reports `Some(0.0)` comfort and unmet
    /// hours, distinct from a no-HVAC free-float run's `None`.
    #[test]
    fn disabled_sentinels_disable_the_axis_without_partial_data() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(
            &mut calc,
            &[
                Some(1.0),
                Some(25.0),
                Some(HEATING_DISABLED_SETPOINT_C),
                Some(COOLING_DISABLED_SETPOINT_C),
            ],
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(0.0));
        assert_eq!(metrics.unmet_load_hours, Some(0.0));
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
    }

    /// A run that never writes a setpoint value reports `None` comfort and
    /// unmet hours: a free-floating home has no band to score, even though
    /// the setpoint columns exist.
    #[test]
    fn no_setpoint_value_reports_none() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(&mut calc, &[Some(1.0), Some(25.0), None, None]).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, None);
        assert_eq!(metrics.unmet_load_hours, None);
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
    }

    /// A null unserved axis beside a valid axis is not partial: a
    /// heating-only home scores its heating band and reports no partial
    /// data.
    #[test]
    fn a_null_unserved_axis_beside_a_valid_axis_is_not_partial() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate_row_opt(&mut calc, &[Some(1.0), Some(21.0), Some(21.0), None]).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(0.0));
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
    }

    /// A single active cooling axis scores alone: a cooling-only home's
    /// heating column is null, and a step above the cooling bound is unmet.
    #[test]
    fn a_single_cooling_axis_scores_alone() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        // 26 C is above the 24.5 C cooling bound (default 1 C deadband).
        accumulate_row_opt(&mut calc, &[Some(1.0), Some(26.0), None, Some(24.0)]).unwrap();
        accumulate_row_opt(&mut calc, &[Some(1.0), Some(23.0), None, Some(24.0)]).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(1.0));
    }

    /// A negative or non-finite deadband is rejected at plan build, not
    /// silently evaluated. Zero stays valid: an exact-setpoint band.
    #[test]
    fn negative_or_non_finite_deadband_is_rejected_at_build() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
        ]);
        let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = MetricsInputPlan::build(&names, &test_config(Some(bad)), &[]).unwrap_err();
            assert!(
                matches!(err, MetricsError::InvalidSetpointDeadband(_)),
                "deadband {bad} must fail closed, got {err}"
            );
        }
        assert!(
            MetricsInputPlan::build(&names, &test_config(Some(0.0)), &[]).is_ok(),
            "a zero deadband is a valid exact-setpoint band"
        );
    }

    /// The default deadband is the shared constant the recording path uses:
    /// with no config value the band widens by 1.0 C.
    #[test]
    fn the_default_deadband_is_the_shared_constant() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
        ]);
        let plan = plan_for(&schema, &test_config(None));
        assert_eq!(
            plan.setpoints
                .as_ref()
                .expect("setpoints resolve")
                .deadband_c,
            DEFAULT_SETPOINT_DEADBAND_C
        );
    }

    /// A `Some(0.0)` deadband evaluates the bare setpoints: the 21.0 C
    /// heating bound is exactly inclusive, so 21.0 C is comfortable and
    /// 20.9 C is unmet.
    #[test]
    fn a_zero_deadband_evaluates_the_bare_setpoints() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(Some(0.0)));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 1.0]),
                (INDOOR_TEMPERATURE_C, vec![21.0, 20.9]),
                (SCHEDULED_HEATING_SETPOINT_COL, vec![21.0, 21.0]),
                (SCHEDULED_COOLING_SETPOINT_COL, vec![24.0, 24.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(1.0));
    }

    /// The exact indoor temperature binding: a schema whose only temperature
    /// columns are Ground and Attic resolves no setpoints, so the comfort
    /// and unmet metrics stay `None` rather than scoring a ground or attic
    /// temperature.
    #[test]
    fn a_schema_without_the_indoor_temperature_column_reports_none() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "Temperature - Ground (C)",
            "Temperature - Attic (C)",
            SCHEDULED_HEATING_SETPOINT_COL,
            SCHEDULED_COOLING_SETPOINT_COL,
        ]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0]),
                ("Temperature - Ground (C)", vec![25.0]),
                ("Temperature - Attic (C)", vec![30.0]),
                (SCHEDULED_HEATING_SETPOINT_COL, vec![21.0]),
                (SCHEDULED_COOLING_SETPOINT_COL, vec![22.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.comfort_hours, None);
        assert_eq!(metrics.unmet_load_hours, None);
    }

    // ── Duration coverage and leap-year normalization tests ────────────

    #[test]
    fn leap_year_energy_is_normalized_without_scaling_instantaneous_peaks() {
        // 2024 is a leap year (366 d = 8784 h). With 1 kW constant load,
        // raw accumulated = 8784 kWh; normalized should be 8760 kWh.
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let config = test_config_full_year(2024, None);
        let mut calc = calc_for(&schema, 3600, &config);

        let rows = 8_784;
        let batch = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![1.0; rows]),
            ("HVAC Heating End Use Electric Power (kW)", vec![1.0; rows]),
        ]);
        accumulate(&mut calc, &batch).unwrap();
        let metrics = calc.finish().unwrap();

        // Normalized total should be 8760 kWh (not 8784).
        assert!(
            (metrics.total_energy_kwh.net_energy_kwh - 8_760.0).abs() < 1e-9,
            "leap-year total should be normalized to 8760 kWh, got {}",
            metrics.total_energy_kwh.net_energy_kwh
        );
        assert!(
            (metrics.total_energy_kwh.duration_hours - 8_784.0).abs() < 1e-9,
            "duration_hours should reflect actual 8784 h"
        );
        assert_eq!(metrics.coverage, SimulationCoverage::LeapYear);
        // Per-end-use should also be normalized.
        let hvac = metrics.total_energy_kwh.per_end_use["hvac_heating"];
        assert!(
            (hvac - 8_760.0).abs() < 1e-9,
            "per-end-use leap-year energy should be normalized to 8760 kWh, got {}",
            hvac
        );
        assert_eq!(
            metrics.peak_power_kw.per_end_use["hvac_heating"], 1.0,
            "instantaneous peaks are not annualized with leap-year energy"
        );
    }

    #[test]
    fn partial_year_is_reported_as_partial_coverage() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config_full_year(2026, None);
        let mut calc = calc_for(&schema, 3600, &config);

        // 4380 hours = half a year.
        let rows = 4_380;
        let batch = build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![1.0; rows])]);
        accumulate(&mut calc, &batch).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.coverage, SimulationCoverage::PartialYear);
        assert!((metrics.total_energy_kwh.net_energy_kwh - 4_380.0).abs() < 1e-9);
        assert!((metrics.simulation_duration_hours - 4_380.0).abs() < 1e-9);
    }

    #[test]
    fn multi_year_is_reported_as_multi_coverage() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config_full_year(2026, None);
        let mut calc = calc_for(&schema, 3600, &config);

        // 17520 hours = 2 years.
        let rows = 17_520;
        let batch = build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![1.0; rows])]);
        accumulate(&mut calc, &batch).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.coverage, SimulationCoverage::MultiYear);
        // Multi-year data is not normalized.
        assert!((metrics.total_energy_kwh.net_energy_kwh - 17_520.0).abs() < 1e-9);
        assert!((metrics.simulation_duration_hours - 17_520.0).abs() < 1e-9);
    }

    #[test]
    fn leap_year_gas_energy_is_normalized_to_standard_year() {
        // Gas energy must be normalized alongside electric in leap-year
        // simulations so that combined_total_energy_kwh() is on a
        // consistent time base.
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, TOTAL_GAS_POWER_THERMS]);
        let config = test_config_full_year(2024, None); // 2024 = leap year
        let mut calc = calc_for(&schema, 3600, &config);

        let rows = 8_784;
        let batch = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![1.0; rows]),
            // 1 therm/h for 8784 h → raw = 8784 therms;
            // normalized (× 8760/8784) → 8760 therms.
            (TOTAL_GAS_POWER_THERMS, vec![1.0; rows]),
        ]);
        accumulate(&mut calc, &batch).unwrap();
        let metrics = calc.finish().unwrap();

        assert_eq!(metrics.coverage, SimulationCoverage::LeapYear);

        let gas = metrics
            .gas_energy
            .as_ref()
            .expect("gas energy should be present");
        // Normalized gas therms: 8784 × (8760/8784) = 8760 therms.
        assert!(
            (gas.total_therms - 8_760.0).abs() < 1e-6,
            "leap-year gas therms should be normalized to 8760, got {}",
            gas.total_therms
        );
        assert!(
            (gas.total_kwh_equivalent
                - Energy::new::<hares_types::si_units::energy::therm>(8_760.0)
                    .get::<kilowatt_hour_marker>())
            .abs()
                < 1e-3,
            "leap-year gas kwh equivalent should be normalized to 8760 therms"
        );

        // Combined total: 8760 (electric) + the 8760 therms in kWh (gas).
        let expected_combined = 8_760.0
            + Energy::new::<hares_types::si_units::energy::therm>(8_760.0)
                .get::<kilowatt_hour_marker>();
        assert!(
            (metrics.combined_total_energy_kwh() - expected_combined).abs() < 1e-3,
            "combined_total_energy_kwh should sum normalized electric and gas"
        );
    }

    // ── Net vs gross energy tests ────────────────────────────────────────

    #[test]
    fn finish_separates_net_consumption_and_pv_generation() {
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // Mixed-sign power: 3 kW import, 2 kW import, -1 kW export (PV generation)
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![3.0, 2.0, -1.0]),
                ("PV End Use Electric Power (kW)", vec![0.0, 0.0, -1.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        // net = 3 + 2 + (-1) = 4 kWh
        assert!(
            (metrics.total_energy_kwh.net_energy_kwh - 4.0).abs() < 1e-9,
            "net_energy_kwh should be 4 kWh, got {}",
            metrics.total_energy_kwh.net_energy_kwh
        );
        // gross_consumption = 3 + 2 = 5 kWh (only positive rows)
        assert!(
            (metrics.total_energy_kwh.gross_consumption_kwh - 5.0).abs() < 1e-9,
            "gross_consumption_kwh should be 5 kWh, got {}",
            metrics.total_energy_kwh.gross_consumption_kwh
        );
        // gross_pv = |-1| = 1 kWh (abs of negative PV rows)
        assert!(
            (metrics.total_energy_kwh.gross_pv_generation_kwh - 1.0).abs() < 1e-9,
            "gross_pv_generation_kwh should be 1 kWh, got {}",
            metrics.total_energy_kwh.gross_pv_generation_kwh
        );
    }

    #[test]
    fn zero_net_with_high_gross_consumption_and_pv_is_correct() {
        // Regression: a PV dwelling with balanced import/export
        // must report gross_consumption > 0, gross_pv > 0, net ≈ 0
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        // 5 kWh imported, 5 kWh exported via PV → net ≈ 0
        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![5.0, -5.0]),
                ("PV End Use Electric Power (kW)", vec![0.0, -5.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        // net ≈ 0 (balanced)
        assert!(
            metrics.total_energy_kwh.net_energy_kwh.abs() < 1e-9,
            "net_energy_kwh should be ~0 for balanced PV dwelling, got {}",
            metrics.total_energy_kwh.net_energy_kwh
        );
        // gross_consumption = 5 kWh
        assert!(
            (metrics.total_energy_kwh.gross_consumption_kwh - 5.0).abs() < 1e-9,
            "gross_consumption_kwh should be 5 kWh even when net ≈ 0, got {}",
            metrics.total_energy_kwh.gross_consumption_kwh
        );
        // gross_pv = 5 kWh
        assert!(
            (metrics.total_energy_kwh.gross_pv_generation_kwh - 5.0).abs() < 1e-9,
            "gross_pv_generation_kwh should be 5 kWh even when net ≈ 0, got {}",
            metrics.total_energy_kwh.gross_pv_generation_kwh
        );
    }

    #[test]
    fn all_negative_power_gives_negative_net_positive_gross_pv() {
        // All PV generation, no import → net is negative, gross_consumption = 0
        let schema =
            schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, "PV End Use Electric Power (kW)"]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![-1.0, -2.0]),
                ("PV End Use Electric Power (kW)", vec![-1.0, -2.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        assert!(
            metrics.total_energy_kwh.net_energy_kwh < 0.0,
            "net_energy_kwh should be negative for pure generation"
        );
        // gross_consumption = 0 (no positive rows)
        assert!(
            metrics.total_energy_kwh.gross_consumption_kwh == 0.0,
            "gross_consumption_kwh should be 0 for pure generation, got {}",
            metrics.total_energy_kwh.gross_consumption_kwh
        );
        // gross_pv = |-1| + |-2| = 3 kWh
        assert!(
            (metrics.total_energy_kwh.gross_pv_generation_kwh - 3.0).abs() < 1e-9,
            "gross_pv_generation_kwh should be 3 kWh, got {}",
            metrics.total_energy_kwh.gross_pv_generation_kwh
        );
    }

    #[test]
    fn combined_total_energy_kwh_includes_gas_when_present() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, TOTAL_GAS_POWER_THERMS]);
        let mut calc = calc_for(&schema, 3600, &test_config(None));

        accumulate(
            &mut calc,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![10.0]),
                (TOTAL_GAS_POWER_THERMS, vec![5.0]),
            ]),
        )
        .unwrap();
        let metrics = calc.finish().unwrap();

        let expected = 10.0
            + Energy::new::<hares_types::si_units::energy::therm>(5.0)
                .get::<kilowatt_hour_marker>();
        assert!(
            (metrics.combined_total_energy_kwh() - expected).abs() < 1e-6,
            "combined should be {expected}, got {}",
            metrics.combined_total_energy_kwh()
        );
    }

    /// A metrics accumulator snapshot applied to a fresh calculator
    /// continues the run bitwise: the fresh calculator feeds the same
    /// post-snapshot rows as the original and both finish to metrics every
    /// float of which carries the same bits.
    #[test]
    fn metrics_snapshot_restores_a_continuing_calculator_bitwise() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            TOTAL_GAS_POWER_THERMS,
            "HVAC Heating End Use Electric Power (kW)",
            "Temperature - Indoor (C)",
        ]);
        let config = test_config(None);
        let mut continuous = calc_for(&schema, 900, &config);
        let mut interrupted = calc_for(&schema, 900, &config);

        let pre = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![1.5, 2.5, 3.5, 0.25]),
            (TOTAL_GAS_POWER_THERMS, vec![0.5, 0.5, 0.75, 0.0]),
            (
                "HVAC Heating End Use Electric Power (kW)",
                vec![0.8, 1.2, 0.0, 0.0],
            ),
            ("Temperature - Indoor (C)", vec![21.0, 22.5, 19.0, 23.0]),
        ]);
        accumulate(&mut continuous, &pre).expect("feed");
        accumulate(&mut interrupted, &pre).expect("feed");

        // The checkpoint: the snapshot crosses JSON, the checkpoint's own
        // encoding.
        let snapshot = continuous.snapshot();
        let json = serde_json::to_string(&snapshot).expect("serialize the snapshot");
        let decoded: MetricsSnapshot = serde_json::from_str(&json).expect("decode the snapshot");
        interrupted
            .apply_snapshot(&decoded)
            .expect("the snapshot applies");

        let post = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![4.5, 5.5, 0.5, 2.05]),
            (TOTAL_GAS_POWER_THERMS, vec![1.25, 0.0, 0.0, 0.5]),
            (
                "HVAC Heating End Use Electric Power (kW)",
                vec![1.4, 1.6, 0.0, 0.2],
            ),
            ("Temperature - Indoor (C)", vec![20.0, 21.5, 22.0, 20.5]),
        ]);
        accumulate(&mut continuous, &post).expect("feed");
        accumulate(&mut interrupted, &post).expect("feed");

        let a = continuous.finish().expect("finish");
        let b = interrupted.finish().expect("finish");
        let bits = |m: &FullSimulationMetrics| {
            serde_json::to_string(m).expect("the metrics encode (equal bits, equal bytes)")
        };
        assert_eq!(
            bits(&a),
            bits(&b),
            "the resumed accumulator's metrics are bitwise the continuous run's"
        );
    }

    /// The accumulator snapshot carries the setpoint state: a calculator
    /// that wrote a finite setpoint and a partial row before the checkpoint
    /// resumes with both the presence flag and nonzero partial-row count.
    #[test]
    fn metrics_snapshot_carries_setpoint_accumulators() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
        ]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 3600, &config);
        accumulate_row_opt(&mut source, &[Some(1.0), Some(21.5), Some(21.0)]).unwrap();
        accumulate_row_opt(&mut source, &[Some(1.0), Some(21.5), Some(f64::NAN)]).unwrap();

        let snapshot = source.snapshot();
        assert!(snapshot.accumulators.saw_setpoint_value);
        assert_eq!(snapshot.accumulators.setpoint_partial_row_count, 1);
        let json = serde_json::to_string(&snapshot).expect("serialize the snapshot");
        let decoded: MetricsSnapshot = serde_json::from_str(&json).expect("decode the snapshot");

        let mut resumed = calc_for(&schema, 3600, &config);
        resumed
            .apply_snapshot(&decoded)
            .expect("the snapshot applies");
        let metrics = resumed.finish().unwrap();
        assert_eq!(metrics.comfort_hours, Some(1.0));
        assert_eq!(metrics.unmet_load_hours, Some(0.0));
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.5));
    }

    /// A snapshot whose input plan was built against a different producer
    /// surface is refused, naming the section.
    #[test]
    fn metrics_snapshot_rejects_a_foreign_plan() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config(None);
        let mut calc = calc_for(&schema, 900, &config);
        accumulate(
            &mut calc,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![2.0])]),
        )
        .unwrap();
        let snapshot = calc.snapshot();

        let wide = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let mut other = calc_for(&wide, 900, &config);
        let err = other
            .apply_snapshot(&snapshot)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("metrics snapshot") && err.contains("input plan"),
            "the refusal names the metrics section and its plan: {err}"
        );
    }

    /// The rolling peak's window state (the ring buffer's position and
    /// contents, the running peaks) restores, so a resumed run's 15/30/60
    /// minute peaks are the continuous run's.
    #[test]
    fn metrics_snapshot_carries_the_rolling_peak_window() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config(None);
        // 900 s steps: the 15-minute window holds 4 readings.
        let mut continuous = calc_for(&schema, 900, &config);
        let mut resumed = calc_for(&schema, 900, &config);

        let pre = build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![3.0, 4.0, 5.0])]);
        accumulate(&mut continuous, &pre).unwrap();
        accumulate(&mut resumed, &pre).unwrap();

        resumed
            .apply_snapshot(&continuous.snapshot())
            .expect("the snapshot applies");

        let post = build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![1.0, 1.0, 2.0])]);
        accumulate(&mut continuous, &post).unwrap();
        accumulate(&mut resumed, &post).unwrap();

        let a = continuous.finish().unwrap().metrics.peak_power_kw;
        let b = resumed.finish().unwrap().metrics.peak_power_kw;
        assert_eq!(
            a.rolling.peak_15min_kw.to_bits(),
            b.rolling.peak_15min_kw.to_bits(),
            "the 15-minute rolling peak is bitwise the continuous run's"
        );
        assert_eq!(
            a.rolling.peak_30min_kw.to_bits(),
            b.rolling.peak_30min_kw.to_bits()
        );
        assert_eq!(
            a.rolling.peak_60min_kw.to_bits(),
            b.rolling.peak_60min_kw.to_bits()
        );
    }

    /// A snapshot whose ring does not fit the receiver's resolution is
    /// refused by the typed error naming both lengths, in debug and
    /// release alike (a silent skip would leave the resumed run's rolling
    /// peaks zeroed). The resolutions here agree: the ring check is the
    /// restore's own backstop behind the resolution gate.
    #[test]
    fn metrics_snapshot_rejects_a_ring_that_does_not_fit() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![5.0])]),
        )
        .unwrap();
        let mut snapshot = source.snapshot();
        // A ring one reading longer than the 900 s resolution's 4: the
        // resolution gate passes it, the ring's own check refuses.
        snapshot.accumulators.rolling_peak.buffer.push(0.0);

        let mut target = calc_for(&schema, 900, &config);
        let err = target
            .apply_snapshot(&snapshot)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("rolling peak ring")
                && err.contains("holds 5 readings")
                && err.contains("needs 4"),
            "the refusal is the typed snapshot error naming both ring \
             lengths: {err}"
        );
    }

    /// A snapshot written at another time resolution is refused, naming
    /// both resolutions: the input plan is resolution-free, so the
    /// refusal is the carried resolution itself.
    #[test]
    fn metrics_snapshot_rejects_a_foreign_time_resolution_by_name() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![5.0])]),
        )
        .unwrap();
        let snapshot = source.snapshot();

        let mut target = calc_for(&schema, 300, &config);
        let err = target
            .apply_snapshot(&snapshot)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("time resolution 900 s") && err.contains("is 300 s"),
            "the refusal names both resolutions: {err}"
        );
    }

    /// Two resolutions whose rings collide (900 s and 1000 s both fill a
    /// 4-reading ring) are still distinct: the snapshot carries the time
    /// resolution and the restore refuses the other one, ring equality
    /// notwithstanding (a blended ring would mix readings taken at
    /// different intervals into the same windows).
    #[test]
    fn metrics_snapshot_rejects_a_resolution_its_ring_collides_with() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![5.0])]),
        )
        .unwrap();
        let snapshot = source.snapshot();

        let mut target = calc_for(&schema, 1000, &config);
        let err = target
            .apply_snapshot(&snapshot)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("time resolution 900 s") && err.contains("is 1000 s"),
            "the refusal names both resolutions: {err}"
        );
    }

    /// `restored` stages a validated replacement: the live calculator is
    /// untouched on success, and a refused section leaves it exactly as it
    /// was (the same accumulators, plan and resolution), so a two-phase
    /// restore can discard the replacement without a rollback.
    #[test]
    fn metrics_snapshot_restored_replacement_leaves_the_live_one_untouched() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config(None);
        let mut live = calc_for(&schema, 900, &config);
        accumulate(
            &mut live,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![5.0, 7.0])]),
        )
        .unwrap();
        let before = live.snapshot();
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![11.0, 13.0])]),
        )
        .unwrap();
        let snapshot = source.snapshot();
        assert_ne!(snapshot, before);

        let replacement = live.restored(&snapshot).expect("the section restores");
        assert_eq!(
            replacement.snapshot(),
            snapshot,
            "the replacement carries the source section's accumulators, not the live ones"
        );
        assert_eq!(
            live.snapshot(),
            before,
            "building the replacement leaves the live calculator unchanged"
        );

        let mut foreign = snapshot.clone();
        foreign.time_res_secs = 300;
        let err = live
            .restored(&foreign)
            .expect_err("the foreign resolution refuses the replacement");
        assert!(err.to_string().contains("time resolution"), "{err}");
        assert_eq!(
            live.snapshot(),
            before,
            "a refused section leaves the live calculator unchanged"
        );
    }

    /// Evolving onto an appended producer surface keeps every scalar,
    /// envelope, comfort, efficiency, rolling-peak and row-count accumulator
    /// bitwise, carries existing end-use totals, and starts the newly
    /// introduced end use clean before it accumulates.
    #[test]
    fn evolve_plan_preserves_accumulators_and_admits_a_new_end_use() {
        let config = test_config(None);
        let old_names: Vec<String> = [
            TOTAL_ELECTRIC_POWER_KW,
            TOTAL_GAS_POWER_THERMS,
            GRID_ELECTRIC_POWER_KW,
            "PV End Use Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
            "Window Transmitted Solar Gain (W)",
            "HVAC Heating Delivered (W)",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect();
        let old_plan = MetricsInputPlan::build(&old_names, &config, &[]).expect("old plan builds");
        let mut source =
            MetricsCalculator::new(old_plan, 3600, &config).expect("old calculator builds");
        source
            .accumulate_row(&[10.0, 0.5, 10.0, -2.0, 4.0, 21.0, 20.0, 300.0, 1_500.0])
            .expect("first row");
        source
            .accumulate_row(&[12.5, 0.25, 12.5, -1.5, 2.5, 19.0, 20.0, 100.0, 1_000.0])
            .expect("second row");
        let before = source.snapshot();

        let mut new_names = old_names.clone();
        new_names.push("EV End Use Electric Power (kW)".to_string());
        let new_plan =
            MetricsInputPlan::build(&new_names, &config, &[]).expect("evolved plan builds");
        let evolved = source.evolve_plan(new_plan).expect("plan evolves");
        assert_eq!(
            source.snapshot(),
            before,
            "evolving leaves the source calculator untouched"
        );

        let after = evolved.snapshot();
        let mut expected_accumulators = before.accumulators.clone();
        expected_accumulators
            .energy_by_end_use
            .insert("ev".to_string(), 0.0);
        expected_accumulators
            .peak_by_end_use
            .insert("ev".to_string(), None);
        assert_eq!(
            after.accumulators, expected_accumulators,
            "every existing accumulator is preserved bitwise and the new end use starts clean"
        );
        assert!(
            after
                .plan
                .end_use_columns
                .iter()
                .any(|(key, _)| key == "ev"),
            "the evolved plan binds the new end-use column"
        );

        let mut evolved = evolved;
        evolved
            .accumulate_row(&[4.0, 0.0, 4.0, 0.0, 1.0, 20.0, 20.0, 0.0, 1_000.0, 3.0])
            .expect("post-evolution row");
        let metrics = evolved.finish().expect("finish");
        let per_end_use = &metrics.total_energy_kwh.per_end_use;
        assert_eq!(per_end_use["hvac_heating"], 7.5);
        assert_eq!(per_end_use["ev"], 3.0);
        assert_eq!(metrics.peak_power_kw.per_end_use["ev"], 3.0);
    }

    /// An end use whose column the evolved plan no longer carries keeps its
    /// prior energy and peak total: evolution remaps accumulators by key
    /// instead of dropping the departed key's history.
    #[test]
    fn evolve_plan_retains_a_removed_end_use_history() {
        let config = test_config(None);
        let old_names: Vec<String> = [
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "Battery End Use Electric Power (kW)",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect();
        let old_plan = MetricsInputPlan::build(&old_names, &config, &[]).expect("old plan builds");
        let mut source =
            MetricsCalculator::new(old_plan, 3600, &config).expect("old calculator builds");
        source
            .accumulate_row(&[6.0, 4.0, 2.0])
            .expect("pre-evolution row");

        let new_names: Vec<String> = [
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect();
        let new_plan =
            MetricsInputPlan::build(&new_names, &config, &[]).expect("evolved plan builds");
        let mut evolved = source.evolve_plan(new_plan).expect("plan evolves");
        let snapshot = evolved.snapshot();
        assert_eq!(
            snapshot.accumulators.energy_by_end_use["battery"],
            2.0 * 3.6e6,
            "the removed end use keeps its accumulated energy"
        );
        assert_eq!(
            snapshot.accumulators.peak_by_end_use["battery"],
            Some(2000.0)
        );
        assert!(
            snapshot
                .plan
                .end_use_columns
                .iter()
                .all(|(key, _)| key != "battery")
        );
        let restored = evolved
            .restored(&snapshot)
            .expect("the evolved calculator restores its own snapshot layout");
        assert_eq!(restored.snapshot(), snapshot);

        evolved
            .accumulate_row(&[3.0, 1.0])
            .expect("post-evolution row");
        let metrics = evolved.finish().expect("finish");
        assert_eq!(metrics.total_energy_kwh.per_end_use["battery"], 2.0);
        assert_eq!(metrics.total_energy_kwh.per_end_use["hvac_heating"], 5.0);
    }

    /// An evolved plan that moves or drops a column an accumulator was fed
    /// from is refused with a typed error, leaving the source calculator
    /// untouched.
    #[test]
    fn evolve_plan_rejects_incompatible_plans_without_mutating_the_source() {
        let config = test_config(None);
        let names: Vec<String> = [TOTAL_ELECTRIC_POWER_KW, TOTAL_GAS_POWER_THERMS]
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        let plan = MetricsInputPlan::build(&names, &config, &[]).expect("plan builds");
        let source = MetricsCalculator::new(plan, 3600, &config).expect("calculator builds");
        let before = source.snapshot();

        let moved_names: Vec<String> = [TOTAL_GAS_POWER_THERMS, TOTAL_ELECTRIC_POWER_KW]
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        let moved =
            MetricsInputPlan::build(&moved_names, &config, &[]).expect("the moved plan builds");
        let err = source
            .evolve_plan(moved)
            .expect_err("moving total electric power must refuse");
        assert!(
            matches!(err, MetricsError::IncompatiblePlan(_)),
            "got: {err:?}"
        );
        assert_eq!(source.snapshot(), before);

        let narrowed =
            MetricsInputPlan::build(&[TOTAL_ELECTRIC_POWER_KW.to_string()], &config, &[])
                .expect("the narrowed plan builds");
        let err = source
            .evolve_plan(narrowed)
            .expect_err("dropping the resolved gas slot must refuse");
        assert!(
            matches!(err, MetricsError::IncompatiblePlan(_)),
            "got: {err:?}"
        );
        assert_eq!(source.snapshot(), before);
    }

    /// Several columns that resolve to one end-use key fold into a single
    /// dense slot, and the other end uses keep their own slots.
    #[test]
    fn duplicate_end_use_columns_fold_into_one_dense_slot() {
        let config = test_config(None);
        let names: Vec<String> = [
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "Battery End Use Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect();
        let plan = MetricsInputPlan::build(&names, &config, &[]).expect("plan builds");
        let mut calc = MetricsCalculator::new(plan, 3600, &config).expect("calculator builds");

        // Slots 1 and 3 both resolve to `hvac_heating`; slot 2 is `battery`.
        calc.accumulate_row(&[10.0, 2.0, 5.0, 3.0])
            .expect("one row");
        let metrics = calc.finish().expect("finish");

        assert_eq!(
            metrics.total_energy_kwh.per_end_use["hvac_heating"], 5.0,
            "the two hvac_heating columns fold into one slot (2 kW + 3 kW over 1 h)"
        );
        assert_eq!(
            metrics.total_energy_kwh.per_end_use["battery"], 5.0,
            "the other end use accumulates independently"
        );
        assert_eq!(
            metrics.total_energy_kwh.per_end_use.len(),
            2,
            "the folded columns leave two distinct keys"
        );
    }

    /// Duplicate columns accumulate in producer order, not merely into the
    /// right key. Ordinary fractional-kW readings make reordering visible in
    /// the sum's bits.
    #[test]
    fn duplicate_end_use_columns_accumulate_in_producer_order_bitwise() {
        let config = test_config(None);
        let names: Vec<String> = [
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
            "HVAC Heating End Use Electric Power (kW)",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect();
        let plan = MetricsInputPlan::build(&names, &config, &[]).expect("plan builds");
        let mut calc = MetricsCalculator::new(plan, 1, &config).expect("calculator builds");
        let duplicate_kw = [1.0001, 2.0002, 3.0003, 4.0004];
        calc.accumulate_row(&[
            1.0,
            duplicate_kw[0],
            duplicate_kw[1],
            duplicate_kw[2],
            duplicate_kw[3],
        ])
        .expect("one row");

        let readings_w = duplicate_kw.map(|value| Unit::Kilowatt.to_si(value));
        let expected_j = readings_w.into_iter().fold(0.0, |sum, value| sum + value);
        let reversed_j = readings_w
            .into_iter()
            .rev()
            .fold(0.0, |sum, value| sum + value);
        assert_ne!(
            expected_j.to_bits(),
            reversed_j.to_bits(),
            "the fixture distinguishes producer order from reverse order"
        );
        assert_eq!(
            calc.snapshot().accumulators.energy_by_end_use["hvac_heating"].to_bits(),
            expected_j.to_bits(),
            "the dense fold preserves the old map loop's column order"
        );
    }

    /// An end use that reads no finite value keeps the `NEG_INFINITY` peak
    /// sentinel, travels through the snapshot as `None`, restores back to
    /// the sentinel, and finalizes as `0.0`.
    #[test]
    fn end_use_peak_sentinel_round_trips_through_snapshot() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        source
            .accumulate_row(&[1.0, f64::NAN])
            .expect("a non-finite end-use value is skipped, not fatal");

        let snapshot = source.snapshot();
        assert_eq!(
            snapshot.accumulators.peak_by_end_use["hvac_heating"], None,
            "an end use with no finite reading travels as None"
        );

        let mut resumed = calc_for(&schema, 900, &config);
        resumed
            .apply_snapshot(&snapshot)
            .expect("the sentinel restores");
        let metrics = resumed.finish().expect("finish");
        assert_eq!(
            metrics.metrics.peak_power_kw.per_end_use["hvac_heating"], 0.0,
            "the restored sentinel finalizes as 0.0"
        );
        assert_eq!(
            metrics.metrics.total_energy_kwh.per_end_use["hvac_heating"], 0.0,
            "the skipped reading contributed no energy"
        );
    }

    /// A cloned calculator owns its dense end-use slots: advancing the
    /// original leaves the clone at the clone point, and feeding both the
    /// same post-clone rows then finishes bitwise equal.
    #[test]
    fn a_cloned_calculator_continues_independently_bitwise() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "Battery End Use Electric Power (kW)",
        ]);
        let config = test_config(None);
        let mut original = calc_for(&schema, 900, &config);
        accumulate(
            &mut original,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 2.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![0.5, 0.25]),
                ("Battery End Use Electric Power (kW)", vec![0.0, 1.5]),
            ]),
        )
        .unwrap();

        let mut cloned = original.clone();
        let at_clone = cloned.snapshot();
        let post = build_batch(vec![
            (TOTAL_ELECTRIC_POWER_KW, vec![3.0, 4.0]),
            ("HVAC Heating End Use Electric Power (kW)", vec![1.0, 0.0]),
            ("Battery End Use Electric Power (kW)", vec![2.0, 0.0]),
        ]);
        accumulate(&mut original, &post).unwrap();
        assert_eq!(
            cloned.snapshot(),
            at_clone,
            "advancing the original must not advance the clone's slots or ring"
        );
        accumulate(&mut cloned, &post).unwrap();

        let a = serde_json::to_string(&original.finish().unwrap()).unwrap();
        let b = serde_json::to_string(&cloned.finish().unwrap()).unwrap();
        assert_eq!(
            a, b,
            "the clone's dense slots copy, so it continues bitwise"
        );
    }

    /// The pre-fold rolling peak: each of the 15/30/60-minute averages is a
    /// separate most-recent-first walk of the ring.
    fn three_walk_rolling_peaks(timestep_h: f64, values: &[f64]) -> (f64, f64, f64) {
        let cap = ((1.0 / timestep_h).ceil() as usize).max(1);
        let window_15min = ((0.25 / timestep_h).ceil() as usize).max(1);
        let window_30min = ((0.5 / timestep_h).ceil() as usize).max(1);
        let window_60min = cap;
        let mut buffer = vec![0.0; cap];
        let mut head = 0usize;
        let mut count = 0usize;
        let (mut peak15, mut peak30, mut peak60) = (0.0_f64, 0.0_f64, 0.0_f64);
        for &value in values {
            buffer[head] = value;
            head = (head + 1) % cap;
            count = (count + 1).min(cap);
            for (window, peak) in [
                (window_15min, &mut peak15),
                (window_30min, &mut peak30),
                (window_60min, &mut peak60),
            ] {
                let n = window.min(count);
                let avg = if n == 0 {
                    0.0
                } else {
                    let mut sum = 0.0;
                    for i in 0..n {
                        sum += buffer[(head + cap - 1 - i) % cap];
                    }
                    sum / n as f64
                };
                if avg > *peak {
                    *peak = avg;
                }
            }
        }
        (peak15, peak30, peak60)
    }

    /// The single-pass ring walk is bitwise the three separate walks it
    /// replaced, across partial, full, wrapped, negative, signed-zero and
    /// NaN rings.
    #[test]
    fn rolling_peak_push_matches_three_window_walks_bitwise() {
        let cases: [&[f64]; 7] = [
            &[],
            &[1.0],
            &[1.0, 2.0, 3.0, 4.0, 5.0],
            &[-1.0, -2.0, 3.0, -4.0, 5.0, -6.0, 7.0, -8.0, 9.0, 10.0],
            &[0.0, -0.0, 0.0, -0.0],
            &[f64::NAN, 1.0, f64::NAN, 2.0],
            // Increasing averages keep each new sum observable in the peak;
            // unlike the integer cases, these sums depend on addition order.
            &[0.1, 0.2, 0.3, 0.4],
        ];
        for timestep_h in [0.25, 0.5, 1.0, 2.0, 1000.0 / 3600.0] {
            for values in cases {
                let (want15, want30, want60) = three_walk_rolling_peaks(timestep_h, values);
                let mut buffer = RollingPeakBuffer::new(timestep_h);
                for &value in values {
                    buffer.push(value);
                }
                assert_eq!(
                    buffer.peak_15min_w.to_bits(),
                    want15.to_bits(),
                    "15-min peak at dt={timestep_h} for {values:?}"
                );
                assert_eq!(
                    buffer.peak_30min_w.to_bits(),
                    want30.to_bits(),
                    "30-min peak at dt={timestep_h} for {values:?}"
                );
                assert_eq!(
                    buffer.peak_60min_w.to_bits(),
                    want60.to_bits(),
                    "60-min peak at dt={timestep_h} for {values:?}"
                );
            }
        }
    }

    /// `apply_snapshot` refuses `bad` before mutating `calc`: the refusal
    /// names `needle` and the calculator's complete snapshot is unchanged.
    fn assert_snapshot_refused(calc: &mut MetricsCalculator, bad: &MetricsSnapshot, needle: &str) {
        let before = calc.snapshot();
        assert!(
            calc.validate_snapshot(bad).is_err(),
            "validate_snapshot itself refuses the section"
        );
        let err = calc
            .apply_snapshot(bad)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "the refusal names the section: {err}");
        assert_eq!(
            calc.snapshot(),
            before,
            "a refused snapshot leaves the accumulator unchanged"
        );
    }

    /// A snapshot whose end-use maps are missing, extra or mismatched keys
    /// is refused atomically, leaving the calculator untouched.
    #[test]
    fn validate_snapshot_rejects_missing_extra_and_mismatched_end_use_keys() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
            "Battery End Use Electric Power (kW)",
        ]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![1.0, 2.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![0.5, 0.25]),
                ("Battery End Use Electric Power (kW)", vec![0.0, 1.5]),
            ]),
        )
        .unwrap();
        let snapshot = source.snapshot();

        let mut missing = snapshot.clone();
        missing.accumulators.energy_by_end_use.remove("battery");
        assert_snapshot_refused(&mut source, &missing, "energy by end use");

        let mut extra = snapshot.clone();
        extra
            .accumulators
            .energy_by_end_use
            .insert("ghost".to_string(), 0.0);
        assert_snapshot_refused(&mut source, &extra, "energy by end use");

        // Replacing a key preserves the map's length: exact key-set equality,
        // not just a count check, must reject both maps.
        let mut mismatched_energy = snapshot.clone();
        mismatched_energy
            .accumulators
            .energy_by_end_use
            .remove("hvac_heating");
        mismatched_energy
            .accumulators
            .energy_by_end_use
            .insert("ghost".to_string(), 0.0);
        assert_snapshot_refused(&mut source, &mismatched_energy, "energy by end use");

        let mut mismatched_peak = snapshot.clone();
        mismatched_peak
            .accumulators
            .peak_by_end_use
            .remove("hvac_heating");
        mismatched_peak
            .accumulators
            .peak_by_end_use
            .insert("ghost".to_string(), Some(0.0));
        assert_snapshot_refused(&mut source, &mismatched_peak, "peak by end use");
    }

    /// A ring position or count outside the ring (or above the rows fed) is
    /// refused atomically rather than silently clamped into a plausible ring.
    #[test]
    fn validate_snapshot_rejects_an_inconsistent_ring_position() {
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![(TOTAL_ELECTRIC_POWER_KW, vec![5.0])]),
        )
        .unwrap();
        let snapshot = source.snapshot();
        let ring_len = snapshot.accumulators.rolling_peak.buffer.len();

        let mut bad_head = snapshot.clone();
        bad_head.accumulators.rolling_peak.head = ring_len;
        assert_snapshot_refused(&mut source, &bad_head, "inconsistent");

        let mut bad_count = snapshot.clone();
        bad_count.accumulators.rolling_peak.count = ring_len + 1;
        assert_snapshot_refused(&mut source, &bad_count, "inconsistent");

        let mut count_exceeds_rows = snapshot.clone();
        count_exceeds_rows.accumulators.rolling_peak.count = 2;
        assert!(count_exceeds_rows.accumulators.rolling_peak.count <= ring_len);
        assert_snapshot_refused(&mut source, &count_exceeds_rows, "inconsistent");
    }

    /// Per-row and per-step counters cannot exceed the checkpoint's row count
    /// (nor be negative or non-finite); any corrupted counter is refused
    /// atomically without mutating live calculator state.
    #[test]
    fn validate_snapshot_rejects_out_of_range_row_and_step_counters_atomically() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            INDOOR_TEMPERATURE_C,
            SCHEDULED_HEATING_SETPOINT_COL,
        ]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 3600, &config);
        accumulate_row_opt(&mut source, &[Some(1.0), Some(21.5), Some(21.0)]).unwrap();
        accumulate_row_opt(&mut source, &[Some(1.0), Some(21.5), Some(f64::NAN)]).unwrap();
        let snapshot = source.snapshot();
        assert_eq!(snapshot.accumulators.total_row_count, 2);

        let mut bad_partial = snapshot.clone();
        bad_partial.accumulators.setpoint_partial_row_count =
            snapshot.accumulators.total_row_count + 1;
        assert_snapshot_refused(&mut source, &bad_partial, "partial-setpoint");

        let mut bad_comfort = snapshot.clone();
        bad_comfort.accumulators.comfort_step_count =
            (snapshot.accumulators.total_row_count + 1) as f64;
        assert_snapshot_refused(&mut source, &bad_comfort, "setpoint step counts");

        let mut bad_unmet = snapshot.clone();
        bad_unmet.accumulators.unmet_step_count =
            (snapshot.accumulators.total_row_count + 1) as f64;
        assert_snapshot_refused(&mut source, &bad_unmet, "setpoint step counts");

        let mut bad_combined = snapshot.clone();
        bad_combined.accumulators.comfort_step_count = 2.0;
        bad_combined.accumulators.unmet_step_count = 1.0;
        assert_snapshot_refused(&mut source, &bad_combined, "setpoint step counts");

        let mut neg_comfort = snapshot.clone();
        neg_comfort.accumulators.comfort_step_count = -1.0;
        assert_snapshot_refused(&mut source, &neg_comfort, "setpoint step counts");

        let mut nan_unmet = snapshot.clone();
        nan_unmet.accumulators.unmet_step_count = f64::NAN;
        assert_snapshot_refused(&mut source, &nan_unmet, "unmet_step_count");
    }

    /// Every floating-point accumulator must remain finite across the
    /// snapshot boundary, including the dense maps and rolling ring.
    #[test]
    fn validate_snapshot_rejects_non_finite_accumulators_atomically() {
        let schema = schema_from_columns(&[
            TOTAL_ELECTRIC_POWER_KW,
            "HVAC Heating End Use Electric Power (kW)",
        ]);
        let config = test_config(None);
        let mut source = calc_for(&schema, 900, &config);
        accumulate(
            &mut source,
            &build_batch(vec![
                (TOTAL_ELECTRIC_POWER_KW, vec![5.0, 7.0]),
                ("HVAC Heating End Use Electric Power (kW)", vec![1.0, 2.0]),
            ]),
        )
        .unwrap();
        let snapshot = source.snapshot();
        let mutators: [fn(&mut MetricsSnapshot); 4] = [
            |snapshot| snapshot.accumulators.total_electric_energy_j = f64::NAN,
            |snapshot| {
                snapshot
                    .accumulators
                    .energy_by_end_use
                    .insert("hvac_heating".to_string(), f64::INFINITY);
            },
            |snapshot| {
                snapshot
                    .accumulators
                    .peak_by_end_use
                    .insert("hvac_heating".to_string(), Some(f64::NAN));
            },
            |snapshot| snapshot.accumulators.rolling_peak.buffer[0] = f64::NAN,
        ];

        for mutate in mutators {
            let mut bad = snapshot.clone();
            mutate(&mut bad);
            assert_snapshot_refused(&mut source, &bad, "non-finite");
        }
    }

    fn zone_metric_test_specs() -> Vec<ZoneMetricSpec> {
        vec![
            ZoneMetricSpec {
                zone_key: "living".to_string(),
                display_name: "Living".to_string(),
                zone_id: ZoneId(1),
                floor_area_m2: 100.0,
                is_conditioned: true,
                served_by_hvac: true,
                has_heating_setpoint: true,
                has_cooling_setpoint: true,
                multi_head: false,
            },
            ZoneMetricSpec {
                zone_key: "study".to_string(),
                display_name: "Study".to_string(),
                zone_id: ZoneId(2),
                floor_area_m2: 50.0,
                is_conditioned: true,
                served_by_hvac: false,
                has_heating_setpoint: true,
                has_cooling_setpoint: true,
                multi_head: false,
            },
            ZoneMetricSpec {
                zone_key: "sunroom".to_string(),
                display_name: "Sunroom".to_string(),
                zone_id: ZoneId(3),
                floor_area_m2: 25.0,
                is_conditioned: false,
                served_by_hvac: false,
                has_heating_setpoint: false,
                has_cooling_setpoint: false,
                multi_head: false,
            },
        ]
    }

    fn zone_metric_test_columns() -> Vec<&'static str> {
        vec![
            TOTAL_ELECTRIC_POWER_KW,
            "Temperature - Living (C)",
            "Temperature - Study (C)",
            "Temperature - Sunroom (C)",
            "Scheduled Heating Setpoint - Living (C)",
            "Scheduled Cooling Setpoint - Living (C)",
            "Scheduled Heating Setpoint - Study (C)",
            "Scheduled Cooling Setpoint - Study (C)",
            "Scheduled Heating Setpoint - Sunroom (C)",
            "Scheduled Cooling Setpoint - Sunroom (C)",
            "Wall Heat Gain - Living (W)",
        ]
    }

    fn multi_head_zone_metric_test_specs() -> Vec<ZoneMetricSpec> {
        let mut specs = zone_metric_test_specs();
        specs[0].multi_head = true;
        specs
    }

    fn multi_head_zone_metric_test_columns() -> Vec<String> {
        let mut available: Vec<String> = zone_metric_test_columns()
            .into_iter()
            .map(str::to_string)
            .collect();
        available.extend(
            [
                "HVAC Heating Delivered - Living (W)",
                "HVAC Cooling Delivered - Living (W)",
                "Multi-Head HVAC Electric Power - Living (W)",
                "Multi-Head Unmet Heating - Living (W)",
                "Multi-Head Unmet Cooling - Living (W)",
            ]
            .into_iter()
            .map(str::to_string),
        );
        available
    }

    fn multi_head_zone_metric_test_plan() -> MetricsInputPlan {
        MetricsInputPlan::build_from_names_with_zones(
            &multi_head_zone_metric_test_columns(),
            Some(0.0),
            &[],
            &multi_head_zone_metric_test_specs(),
        )
        .expect("the multi-head zone plan builds")
    }

    const MULTI_HEAD_ZONE_METRIC_TEST_ROW: [f64; 16] = [
        0.0, 21.0, 22.0, 50.0, 20.0, 24.0, 20.0, 24.0, 20.0, 24.0, 100.0, 2000.0, 0.0, 1000.0,
        500.0, 0.0,
    ];

    fn zone_metric_calculator(specs: &[ZoneMetricSpec]) -> MetricsCalculator {
        let available: Vec<String> = zone_metric_test_columns()
            .into_iter()
            .map(str::to_string)
            .collect();
        let plan = MetricsInputPlan::build_from_names_with_zones(&available, Some(0.0), &[], specs)
            .expect("zone metrics plan builds");
        let config = test_config(Some(0.0));
        MetricsCalculator::new(plan, 3600, &config).expect("calculator builds")
    }

    #[test]
    fn secondary_zone_partial_setpoint_counts_the_row_once() {
        let specs = zone_metric_test_specs();
        let mut calculator = zone_metric_calculator(&specs);
        let row = |study_heat: f64| {
            vec![
                0.0,
                21.0,
                22.0,
                f64::NAN,
                20.0,
                24.0,
                study_heat,
                24.0,
                f64::NAN,
                f64::NAN,
                0.0,
            ]
        };
        calculator.accumulate_row(&row(20.0)).unwrap();
        calculator.accumulate_row(&row(f64::NAN)).unwrap();
        let snapshot = calculator.snapshot();
        assert_eq!(snapshot.accumulators.setpoint_partial_row_count, 1);
        let metrics = calculator.finish().unwrap();
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.5));
        let study = metrics.zone_metrics.get("study").expect("study metrics");
        assert_eq!(study.comfort_hours, Some(2.0));
        assert_eq!(study.unmet_load_hours, Some(0.0));
    }

    #[test]
    fn multi_zone_ignores_legacy_partial_rows_and_counts_zone_partial_rows() {
        let specs = zone_metric_test_specs();
        let mut available: Vec<String> = vec![
            TOTAL_ELECTRIC_POWER_KW.to_string(),
            INDOOR_TEMPERATURE_C.to_string(),
            SCHEDULED_HEATING_SETPOINT_COL.to_string(),
            SCHEDULED_COOLING_SETPOINT_COL.to_string(),
        ];
        available.extend(zone_metric_test_columns().into_iter().map(str::to_string));
        let plan =
            MetricsInputPlan::build_from_names_with_zones(&available, Some(0.0), &[], &specs)
                .expect("mixed plan builds");
        let mut calculator =
            MetricsCalculator::new(plan, 3600, &test_config(Some(0.0))).expect("calculator builds");
        let mut row = vec![0.0; available.len()];
        // Slot 0 total power, 1 indoor temp, 2 legacy heating, 3 legacy cooling.
        row[0] = 1.0;
        row[1] = 21.0;
        row[2] = f64::NAN;
        row[3] = 24.0;
        // Offset 4 holds the zone metric columns.
        row[4] = 0.0;
        row[5] = 21.0;
        row[6] = 22.0;
        row[7] = f64::NAN;
        row[8] = 20.0;
        row[9] = 24.0;
        row[10] = 20.0;
        row[11] = 24.0;
        calculator.accumulate_row(&row).unwrap();
        assert_eq!(
            calculator
                .snapshot()
                .accumulators
                .setpoint_partial_row_count,
            0,
            "a multi-zone plan ignores the legacy building-level chain entirely"
        );

        let mut zone_partial = vec![0.0; available.len()];
        zone_partial[0] = 1.0;
        zone_partial[1] = 21.0;
        zone_partial[2] = 20.0;
        zone_partial[3] = 24.0;
        zone_partial[4] = 0.0;
        zone_partial[5] = 21.0;
        zone_partial[6] = 22.0;
        zone_partial[7] = 20.0;
        zone_partial[8] = 20.0;
        zone_partial[9] = 24.0;
        zone_partial[10] = f64::NAN;
        zone_partial[11] = 24.0;
        calculator.accumulate_row(&zone_partial).unwrap();
        assert_eq!(
            calculator
                .snapshot()
                .accumulators
                .setpoint_partial_row_count,
            1,
            "a multi-zone row with a partial conditioned-zone axis counts once"
        );
        let metrics = calculator.finish().unwrap();
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.5));
    }

    #[test]
    fn zone_setpoint_column_shapes_match_finish_scoring() {
        let shapes: [(&str, Vec<&str>, bool, bool, bool); 5] = [
            (
                "scheduled",
                vec![
                    "Scheduled Heating Setpoint - Living (C)",
                    "Scheduled Cooling Setpoint - Living (C)",
                ],
                true,
                true,
                true,
            ),
            (
                "runtime",
                vec![
                    "Runtime Heating Setpoint - Living (C)",
                    "Runtime Cooling Setpoint - Living (C)",
                ],
                true,
                true,
                true,
            ),
            (
                "heating-only",
                vec!["Scheduled Heating Setpoint - Living (C)"],
                true,
                false,
                true,
            ),
            (
                "cooling-only",
                vec!["Runtime Cooling Setpoint - Living (C)"],
                false,
                true,
                true,
            ),
            ("none", Vec::new(), false, false, false),
        ];
        for (label, extra_columns, has_heating, has_cooling, expected) in shapes {
            let specs = vec![ZoneMetricSpec {
                zone_key: "living".to_string(),
                display_name: "Living".to_string(),
                zone_id: ZoneId(1),
                floor_area_m2: 100.0,
                is_conditioned: true,
                served_by_hvac: true,
                has_heating_setpoint: has_heating,
                has_cooling_setpoint: has_cooling,
                multi_head: false,
            }];
            let mut available: Vec<String> = vec![
                TOTAL_ELECTRIC_POWER_KW.to_string(),
                "Temperature - Living (C)".to_string(),
            ];
            available.extend(extra_columns.into_iter().map(str::to_string));
            let plan =
                MetricsInputPlan::build_from_names_with_zones(&available, Some(0.0), &[], &specs)
                    .unwrap_or_else(|err| panic!("{label}: the plan builds: {err}"));
            let zone = &plan.zone_inputs[0];
            assert_eq!(
                zone_has_setpoint_columns(zone),
                expected,
                "{label}: the shared helper reports whether the zone carries any setpoint slot"
            );
            let slots = (
                zone.temperature_slot,
                zone.heating.scheduled_slot,
                zone.heating.runtime_slot,
                zone.cooling.scheduled_slot,
                zone.cooling.runtime_slot,
            );
            let mut calculator = MetricsCalculator::new(plan, 3600, &test_config(Some(0.0)))
                .expect("calculator builds");
            let mut row = vec![0.0; available.len()];
            row[0] = 1.0;
            row[slots.0] = 21.0;
            if let Some(slot) = slots.1.or(slots.2) {
                row[slot] = 20.0;
            }
            if let Some(slot) = slots.3.or(slots.4) {
                row[slot] = 24.0;
            }
            calculator.accumulate_row(&row).expect("row accumulates");
            let metrics = calculator.finish().expect("metrics finish");
            let living = metrics.zone_metrics.get("living").expect("living metrics");
            assert_eq!(
                living.comfort_hours.is_some(),
                expected,
                "{label}: finish scores a conditioned zone exactly when the helper finds setpoint columns"
            );
        }
    }

    #[test]
    fn null_sentinel_and_unconditioned_zone_setpoints_are_not_partial() {
        let specs = zone_metric_test_specs();
        let mut calculator = zone_metric_calculator(&specs);
        accumulate_row_opt(
            &mut calculator,
            &[
                Some(0.0),
                Some(21.0),
                Some(22.0),
                Some(50.0),
                Some(HEATING_DISABLED_SETPOINT_C),
                Some(COOLING_DISABLED_SETPOINT_C),
                None,
                Some(24.0),
                Some(f64::NAN),
                Some(f64::NAN),
                Some(0.0),
            ],
        )
        .unwrap();
        assert_eq!(
            calculator
                .snapshot()
                .accumulators
                .setpoint_partial_row_count,
            0
        );
        let metrics = calculator.finish().unwrap();
        assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
    }

    #[test]
    fn partial_setpoint_fraction_presence_follows_scored_setpoint_surfaces() {
        // Per-zone only (no legacy setpoint columns): configured -> Some(0.0).
        let specs = zone_metric_test_specs();
        let mut zoned = zone_metric_calculator(&specs);
        zoned
            .accumulate_row(&[
                0.0,
                21.0,
                22.0,
                50.0,
                20.0,
                24.0,
                20.0,
                24.0,
                f64::NAN,
                f64::NAN,
                0.0,
            ])
            .unwrap();
        assert_eq!(
            zoned
                .finish()
                .unwrap()
                .rows_with_partial_setpoint_data_fraction,
            Some(0.0)
        );

        // No scored setpoint surface at all -> None.
        let schema = schema_from_columns(&[TOTAL_ELECTRIC_POWER_KW, INDOOR_TEMPERATURE_C]);
        let mut legacy = calc_for(&schema, 3600, &test_config(None));
        legacy.accumulate_row(&[1.0, 21.0]).unwrap();
        assert_eq!(
            legacy
                .finish()
                .unwrap()
                .rows_with_partial_setpoint_data_fraction,
            None
        );

        // Unconditioned-zone setpoint columns only -> None.
        let unconditioned = vec![ZoneMetricSpec {
            zone_key: "sunroom".to_string(),
            display_name: "Sunroom".to_string(),
            zone_id: ZoneId(3),
            floor_area_m2: 25.0,
            is_conditioned: false,
            served_by_hvac: false,
            has_heating_setpoint: false,
            has_cooling_setpoint: false,
            multi_head: false,
        }];
        let mut only_unconditioned = zone_metric_calculator(&unconditioned);
        only_unconditioned
            .accumulate_row(&[
                0.0,
                21.0,
                22.0,
                50.0,
                20.0,
                24.0,
                20.0,
                24.0,
                f64::NAN,
                f64::NAN,
                0.0,
            ])
            .unwrap();
        assert_eq!(
            only_unconditioned
                .finish()
                .unwrap()
                .rows_with_partial_setpoint_data_fraction,
            None
        );
    }

    #[test]
    fn partial_setpoint_snapshot_round_trip_matches_the_continuous_finish() {
        let specs = zone_metric_test_specs();
        let mut continuous = zone_metric_calculator(&specs);
        let mut interrupted = zone_metric_calculator(&specs);
        let partial_row = [
            0.0,
            21.0,
            22.0,
            f64::NAN,
            20.0,
            24.0,
            f64::NAN,
            24.0,
            f64::NAN,
            f64::NAN,
            0.0,
        ];
        let clean_row = [
            0.0,
            21.0,
            22.0,
            f64::NAN,
            20.0,
            24.0,
            20.0,
            24.0,
            f64::NAN,
            f64::NAN,
            0.0,
        ];
        continuous.accumulate_row(&partial_row).unwrap();
        interrupted.accumulate_row(&partial_row).unwrap();
        let snapshot = continuous.snapshot();
        let json = serde_json::to_string(&snapshot).expect("snapshot serializes");
        let decoded: MetricsSnapshot = serde_json::from_str(&json).expect("snapshot decodes");
        interrupted
            .apply_snapshot(&decoded)
            .expect("snapshot applies");
        continuous.accumulate_row(&clean_row).unwrap();
        interrupted.accumulate_row(&clean_row).unwrap();
        let a = continuous.finish().unwrap();
        let b = interrupted.finish().unwrap();
        assert_eq!(
            serde_json::to_string(&a).expect("metrics encode"),
            serde_json::to_string(&b).expect("metrics encode")
        );
        assert_eq!(a.rows_with_partial_setpoint_data_fraction, Some(0.5));
    }

    #[test]
    fn multi_zone_metrics_score_eligible_zones_and_weight_the_summary_by_area() {
        let specs = zone_metric_test_specs();
        let mut calculator = zone_metric_calculator(&specs);
        let rows = [
            [21.0, 22.0, 50.0],
            [26.0, 18.0, 51.0],
            [30.0, 18.0, 52.0],
            [21.0, 18.0, 53.0],
        ];
        for (row_index, [living, study, sunroom]) in rows.into_iter().enumerate() {
            let row = vec![
                0.0,
                living,
                study,
                sunroom,
                20.0,
                24.0,
                20.0,
                24.0,
                f64::NAN,
                f64::NAN,
                if row_index == 0 { 1000.0 } else { 0.0 },
            ];
            calculator.accumulate_row(&row).expect("row accumulates");
        }
        let metrics = calculator.finish().expect("metrics finish");
        let living = metrics.zone_metrics.get("living").expect("living entry");
        assert_eq!(living.display_name, "Living");
        assert_eq!(living.floor_area_m2, 100.0);
        assert!(living.is_conditioned);
        assert!(living.served_by_hvac);
        assert_eq!(living.comfort_hours, Some(2.0));
        assert_eq!(living.unmet_load_hours, Some(2.0));
        assert_eq!(living.unmet_heating_hours, Some(0.0));
        assert_eq!(living.unmet_cooling_hours, Some(2.0));
        assert_eq!(living.mean_temp_c, Some(24.5));
        assert_eq!(living.min_temp_c, Some(21.0));
        assert_eq!(living.max_temp_c, Some(30.0));
        let living_envelope = living
            .envelope_loads_kwh
            .as_ref()
            .expect("living envelope loads");
        assert!((living_envelope.opaque_conduction_kwh - 1.0).abs() < 1e-12);

        let study = metrics.zone_metrics.get("study").expect("study entry");
        assert!(study.is_conditioned);
        assert!(!study.served_by_hvac);
        assert_eq!(study.comfort_hours, Some(1.0));
        assert_eq!(study.unmet_load_hours, Some(3.0));
        assert_eq!(study.unmet_heating_hours, Some(3.0));
        assert_eq!(study.unmet_cooling_hours, Some(0.0));

        let sunroom = metrics.zone_metrics.get("sunroom").expect("sunroom entry");
        assert!(!sunroom.is_conditioned);
        assert_eq!(sunroom.comfort_hours, None);
        assert_eq!(sunroom.unmet_load_hours, None);
        assert_eq!(sunroom.unmet_heating_hours, None);
        assert_eq!(sunroom.unmet_cooling_hours, None);

        let expected_comfort = (100.0 * 2.0 + 50.0 * 1.0) / 150.0;
        let expected_unmet = (100.0 * 2.0 + 50.0 * 3.0) / 150.0;
        assert!((metrics.comfort_hours.unwrap() - expected_comfort).abs() < 1e-12);
        assert!((metrics.unmet_load_hours.unwrap() - expected_unmet).abs() < 1e-12);
        assert_eq!(metrics.worst_zone_unmet_load_hours, Some(3.0));
    }

    #[test]
    fn multi_zone_metrics_plan_rejects_missing_zone_temperature_telemetry() {
        let available: Vec<String> = vec![
            TOTAL_ELECTRIC_POWER_KW.to_string(),
            "Temperature - Living (C)".to_string(),
            "Scheduled Heating Setpoint - Living (C)".to_string(),
            "Scheduled Cooling Setpoint - Living (C)".to_string(),
            "Scheduled Heating Setpoint - Study (C)".to_string(),
            "Scheduled Cooling Setpoint - Study (C)".to_string(),
            "Scheduled Heating Setpoint - Sunroom (C)".to_string(),
            "Scheduled Cooling Setpoint - Sunroom (C)".to_string(),
        ];
        let err = MetricsInputPlan::build_from_names_with_zones(
            &available,
            Some(0.0),
            &[],
            &zone_metric_test_specs(),
        )
        .expect_err("missing per-zone temperature must fail");
        assert!(matches!(err, MetricsError::MissingRequiredColumn(_)));
        assert!(err.to_string().contains("Study"));
    }

    #[test]
    fn multi_zone_conditioned_zones_without_setpoints_report_no_band_metrics() {
        let mut specs = zone_metric_test_specs();
        for zone in &mut specs {
            zone.has_heating_setpoint = false;
            zone.has_cooling_setpoint = false;
        }
        let available: Vec<String> = [
            TOTAL_ELECTRIC_POWER_KW,
            "Temperature - Living (C)",
            "Temperature - Study (C)",
            "Temperature - Sunroom (C)",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let plan =
            MetricsInputPlan::build_from_names_with_zones(&available, Some(0.0), &[], &specs)
                .expect("setpoint-free zones do not require setpoint columns");
        let config = test_config(Some(0.0));
        let mut calculator =
            MetricsCalculator::new(plan, 3600, &config).expect("calculator builds");
        calculator
            .accumulate_row(&[0.0, 21.0, 22.0, 50.0])
            .expect("row accumulates");

        let metrics = calculator.finish().expect("metrics finish");
        assert_eq!(metrics.zone_metrics["living"].comfort_hours, None);
        assert_eq!(metrics.zone_metrics["living"].unmet_load_hours, None);
        assert_eq!(metrics.zone_metrics["study"].comfort_hours, None);
        assert_eq!(metrics.zone_metrics["study"].unmet_load_hours, None);
        assert_eq!(metrics.comfort_hours, None);
        assert_eq!(metrics.unmet_load_hours, None);
        assert_eq!(metrics.worst_zone_unmet_load_hours, None);
    }

    #[test]
    fn multi_zone_metrics_reject_a_non_positive_eligible_area() {
        let mut specs = zone_metric_test_specs();
        specs[0].floor_area_m2 = 0.0;
        specs[1].floor_area_m2 = 0.0;
        let mut calculator = zone_metric_calculator(&specs);
        let row = vec![
            0.0,
            21.0,
            22.0,
            50.0,
            20.0,
            24.0,
            20.0,
            24.0,
            f64::NAN,
            f64::NAN,
            0.0,
        ];
        calculator.accumulate_row(&row).expect("row accumulates");
        let err = calculator
            .finish()
            .expect_err("zero eligible area must fail closed");
        assert!(matches!(err, MetricsError::InvalidEligibleArea(_)));
    }

    #[test]
    fn multi_zone_metrics_snapshot_round_trips_zone_plan_and_accumulators() {
        let specs = zone_metric_test_specs();
        let mut source = zone_metric_calculator(&specs);
        let row = vec![
            0.0,
            21.0,
            22.0,
            50.0,
            20.0,
            24.0,
            20.0,
            24.0,
            f64::NAN,
            f64::NAN,
            0.0,
        ];
        source.accumulate_row(&row).expect("row accumulates");
        let snapshot = source.snapshot();
        assert_eq!(snapshot.plan.zone_inputs.len(), 3);
        assert_eq!(snapshot.accumulators.zone_accumulators.len(), 3);
        let restored = source.restored(&snapshot).expect("snapshot restores");
        assert_eq!(restored.snapshot(), snapshot);
        assert_eq!(
            restored.finish().expect("restored metrics finish"),
            source.clone().finish().expect("source metrics finish")
        );
    }

    #[test]
    fn multi_zone_metrics_snapshot_rejects_unmet_breakdowns_above_the_zone_total() {
        let specs = zone_metric_test_specs();
        let mut source = zone_metric_calculator(&specs);
        let row = vec![
            0.0,
            21.0,
            18.0,
            50.0,
            20.0,
            24.0,
            20.0,
            24.0,
            f64::NAN,
            f64::NAN,
            0.0,
        ];
        source.accumulate_row(&row).expect("row accumulates");
        let snapshot = source.snapshot();
        let before = snapshot.clone();

        for mutate in [
            (|zone: &mut ZoneMetricAccumulatorSnapshot| {
                zone.unmet_heating_step_count = 2.0;
            }) as fn(&mut ZoneMetricAccumulatorSnapshot),
            |zone| {
                zone.unmet_cooling_step_count = 2.0;
            },
        ] {
            let mut bad = snapshot.clone();
            mutate(&mut bad.accumulators.zone_accumulators[1]);
            let err = source
                .restored(&bad)
                .expect_err("an unmet breakdown cannot exceed the zone's unmet total");
            assert!(
                err.to_string().contains("unmet"),
                "the refusal names the invalid unmet counters: {err}"
            );
            assert_eq!(
                source.snapshot(),
                before,
                "a rejected zone metrics restore leaves the calculator unchanged"
            );
        }
    }
    #[test]
    fn zone_envelope_loads_integrate_interzone_transfer_columns() {
        let specs = zone_metric_test_specs();
        let mut available: Vec<String> = zone_metric_test_columns()
            .into_iter()
            .map(str::to_string)
            .collect();
        available.push("Interzone Partition Heat Gain - Living (W)".to_string());
        available.push("Interzone Sensible Heat Gain - Living (W)".to_string());
        let plan =
            MetricsInputPlan::build_from_names_with_zones(&available, Some(0.0), &[], &specs)
                .expect("plan builds with interzone columns");
        let mut calculator =
            MetricsCalculator::new(plan, 3600, &test_config(Some(0.0))).expect("calculator builds");
        for _ in 0..2 {
            let row = vec![
                0.0,
                21.0,
                18.0,
                50.0,
                20.0,
                24.0,
                20.0,
                24.0,
                f64::NAN,
                f64::NAN,
                0.0,
                400.0,
                -100.0,
            ];
            calculator.accumulate_row(&row).expect("row accumulates");
        }
        let metrics = calculator.finish().expect("metrics finish");
        let living = metrics
            .zone_metrics
            .get("living")
            .and_then(|zone| zone.envelope_loads_kwh.as_ref())
            .expect("living per-zone envelope loads");
        assert!((living.interzone_partition_kwh - 0.8).abs() < 1e-12);
        assert!((living.interzone_sensible_kwh + 0.2).abs() < 1e-12);
    }

    #[test]
    fn zone_metrics_report_none_temperature_when_no_sample_is_finite() {
        let specs = zone_metric_test_specs();
        let mut calculator = zone_metric_calculator(&specs);
        for _ in 0..2 {
            let row = vec![
                0.0,
                f64::NAN,
                f64::NAN,
                f64::NAN,
                20.0,
                24.0,
                20.0,
                24.0,
                f64::NAN,
                f64::NAN,
                0.0,
            ];
            calculator.accumulate_row(&row).expect("row accumulates");
        }
        let metrics = calculator.finish().expect("metrics finish");
        let living = metrics.zone_metrics.get("living").expect("living entry");
        assert_eq!(living.mean_temp_c, None);
        assert_eq!(living.min_temp_c, None);
        assert_eq!(living.max_temp_c, None);
    }

    #[test]
    fn multi_head_zone_metrics_populate_five_fields_only_for_multi_head_zones() {
        let mut calculator = MetricsCalculator::new(
            multi_head_zone_metric_test_plan(),
            3600,
            &test_config(Some(0.0)),
        )
        .expect("calculator builds");
        calculator
            .accumulate_row(&MULTI_HEAD_ZONE_METRIC_TEST_ROW)
            .expect("the multi-head row accumulates");
        let metrics = calculator.finish().expect("metrics finish");

        let living = metrics.zone_metrics.get("living").expect("living metrics");
        assert_eq!(living.hvac_electric_kwh, Some(1.0));
        assert_eq!(living.hvac_heating_delivered_kwh, Some(2.0));
        assert_eq!(living.hvac_cooling_delivered_kwh, Some(0.0));
        assert_eq!(living.unmet_heating_kwh, Some(0.5));
        assert_eq!(living.unmet_cooling_kwh, Some(0.0));
        let living_json = serde_json::to_value(living).expect("living metrics serialize");
        for field in [
            "hvac_electric_kwh",
            "hvac_heating_delivered_kwh",
            "hvac_cooling_delivered_kwh",
            "unmet_heating_kwh",
            "unmet_cooling_kwh",
        ] {
            assert!(
                living_json.get(field).is_some(),
                "a multi-head zone serializes {field}: {living_json}"
            );
        }

        let study = metrics.zone_metrics.get("study").expect("study metrics");
        assert_eq!(study.hvac_electric_kwh, None);
        assert_eq!(study.hvac_heating_delivered_kwh, None);
        assert_eq!(study.hvac_cooling_delivered_kwh, None);
        assert_eq!(study.unmet_heating_kwh, None);
        assert_eq!(study.unmet_cooling_kwh, None);
        let study_json = serde_json::to_value(study).expect("study metrics serialize");
        for field in [
            "hvac_electric_kwh",
            "hvac_heating_delivered_kwh",
            "hvac_cooling_delivered_kwh",
            "unmet_heating_kwh",
            "unmet_cooling_kwh",
        ] {
            assert!(
                study_json.get(field).is_none(),
                "a non-multi-head zone omits {field}: {study_json}"
            );
        }
    }

    #[test]
    fn multi_head_zone_metrics_plan_requires_the_three_columns() {
        let specs = multi_head_zone_metric_test_specs();
        let available: Vec<String> = zone_metric_test_columns()
            .into_iter()
            .map(str::to_string)
            .collect();
        let err = MetricsInputPlan::build_from_names_with_zones(&available, Some(0.0), &[], &specs)
            .expect_err("a multi-head zone without its columns fails closed");
        assert!(matches!(err, MetricsError::MissingRequiredColumn(_)));
        assert!(
            err.to_string()
                .contains("Multi-Head HVAC Electric Power - Living (W)"),
            "the failure names the missing multi-head column: {err}"
        );
    }

    #[test]
    fn multi_head_zone_metrics_plan_requires_delivered_energy_columns() {
        let specs = multi_head_zone_metric_test_specs();
        for omitted in [
            "HVAC Heating Delivered - Living (W)",
            "HVAC Cooling Delivered - Living (W)",
        ] {
            let available: Vec<String> = multi_head_zone_metric_test_columns()
                .into_iter()
                .filter(|name| name != omitted)
                .collect();
            let err =
                MetricsInputPlan::build_from_names_with_zones(&available, Some(0.0), &[], &specs)
                    .expect_err("a multi-head zone missing a delivered column fails closed");
            assert!(
                matches!(err, MetricsError::MissingRequiredColumn(_)),
                "{err:?}"
            );
            assert!(err.to_string().contains(omitted), "{err}");
        }
    }

    #[test]
    fn multi_head_zone_accumulators_validate_and_round_trip() {
        let mut source = MetricsCalculator::new(
            multi_head_zone_metric_test_plan(),
            3600,
            &test_config(Some(0.0)),
        )
        .expect("calculator builds");
        source
            .accumulate_row(&MULTI_HEAD_ZONE_METRIC_TEST_ROW)
            .expect("the multi-head row accumulates");
        let snapshot = source.snapshot();
        let accumulator = &snapshot.accumulators.zone_accumulators[0];
        assert_eq!(accumulator.hvac_electric_j, 3_600_000.0);
        assert_eq!(accumulator.unmet_heating_j, 1_800_000.0);
        assert_eq!(accumulator.unmet_cooling_j, 0.0);
        let json = serde_json::to_string(&snapshot).expect("snapshot serializes");
        let decoded: MetricsSnapshot = serde_json::from_str(&json).expect("snapshot decodes");
        let restored = source.restored(&decoded).expect("snapshot restores");
        assert_eq!(restored.snapshot(), snapshot);
        assert_eq!(
            restored.finish().expect("restored metrics finish"),
            source.clone().finish().expect("source metrics finish")
        );

        for (field, mutate) in [
            (
                "hvac_electric_j",
                (|zone: &mut ZoneMetricAccumulatorSnapshot| zone.hvac_electric_j = -1.0)
                    as fn(&mut ZoneMetricAccumulatorSnapshot),
            ),
            (
                "unmet_heating_j",
                |zone: &mut ZoneMetricAccumulatorSnapshot| zone.unmet_heating_j = f64::NAN,
            ),
            (
                "unmet_cooling_j",
                |zone: &mut ZoneMetricAccumulatorSnapshot| zone.unmet_cooling_j = -0.5,
            ),
        ] {
            let mut bad = snapshot.clone();
            mutate(&mut bad.accumulators.zone_accumulators[0]);
            let err = source
                .restored(&bad)
                .expect_err("a negative or non-finite multi-head accumulator is refused");
            assert!(
                err.to_string().contains(field),
                "the refusal names {field}: {err}"
            );
        }
    }

    #[test]
    fn evolve_plan_rejects_changed_multi_head_zone_metadata_or_slots() {
        let specs = multi_head_zone_metric_test_specs();
        let names = multi_head_zone_metric_test_columns();
        let plan = MetricsInputPlan::build_from_names_with_zones(&names, Some(0.0), &[], &specs)
            .expect("the multi-head plan builds");
        let source =
            MetricsCalculator::new(plan, 3600, &test_config(Some(0.0))).expect("calculator builds");
        let before = source.snapshot();

        let mut changed_meta = specs.clone();
        changed_meta[0].multi_head = false;
        let mut names_without_multi_head = zone_metric_test_columns()
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        names_without_multi_head.extend(
            [
                "HVAC Heating Delivered - Living (W)",
                "HVAC Cooling Delivered - Living (W)",
            ]
            .into_iter()
            .map(str::to_string),
        );
        let plan = MetricsInputPlan::build_from_names_with_zones(
            &names_without_multi_head,
            Some(0.0),
            &[],
            &changed_meta,
        )
        .expect("the non-multi-head plan builds");
        let err = source
            .evolve_plan(plan)
            .expect_err("a zone's multi-head metadata change must refuse");
        assert!(matches!(err, MetricsError::IncompatiblePlan(_)));
        assert_eq!(source.snapshot(), before);

        let mut moved_names = names.clone();
        // Swap two multi-head-only inputs so the legacy envelope and setpoint
        // comparisons cannot make this refusal pass vacuously.
        moved_names.swap(13, 14);
        let plan =
            MetricsInputPlan::build_from_names_with_zones(&moved_names, Some(0.0), &[], &specs)
                .expect("the moved-slot plan builds");
        let err = source
            .evolve_plan(plan)
            .expect_err("a multi-head slot move must refuse");
        assert!(matches!(err, MetricsError::IncompatiblePlan(_)));
        assert_eq!(source.snapshot(), before);
    }
}
