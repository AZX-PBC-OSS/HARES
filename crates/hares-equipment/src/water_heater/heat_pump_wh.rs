//! Heat pump water heater model.

use std::borrow::Cow;
use std::time::Duration;

use chrono::Timelike;
use hares_physics::biquadratic::BiquadraticCurve;
use hares_physics::water_density_kg_m3;
use hares_types::{
    AmbientAirTemps, BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities,
    CoreFlows, CoreOutput, CorePerformance, CoreState, DRLevel, DutyCycleComponent, ElectricPower,
    EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage, FluidNodeId,
    FluidType, FuelType, HaresError, HeatTransferDirection, LoopId, OperatingMode,
    PortContribution, PortDeclaration, PortSlots, ScheduleSource, ScheduleSourceState, Telemetry,
    TelemetryField, TelemetrySlotCache, ThermalCategory, UsageGroup, Warning,
    demand_response_command, telemetry_keys as tk, validate_usage_multiplier,
};
use serde::{Deserialize, Serialize};

use crate::schedule_helpers::{capture_schedule_source_state, restore_optional_source};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

pub use super::hpwh_compressor::ElementHpControlMode;
use super::hpwh_compressor::{
    DEFAULT_BACKUP_EFFICIENCY, DEFAULT_BACKUP_ELEMENT_POWER_W, DEFAULT_BACKUP_ENABLE_OFFSET_C,
    DEFAULT_CAPACITY_CURVE, DEFAULT_COMPRESSOR_POWER_W, DEFAULT_COP_CURVE, DEFAULT_DEADBAND_C,
    DEFAULT_FAN_POWER_W, DEFAULT_INLET_WET_BULB_BOUNDS_C, DEFAULT_LOST_HEAT_FRACTION,
    DEFAULT_LOW_POWER_CAPACITY_CURVE, DEFAULT_LOW_POWER_COP_CURVE,
    DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C, DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C,
    DEFAULT_MAX_AMBIENT_TEMP_C, DEFAULT_MIN_AMBIENT_TEMP_C, DEFAULT_MIN_ON_TIME_S,
    DEFAULT_PARASITIC_POWER_W, DEFAULT_RATED_COP, DEFAULT_SHR, DEFAULT_TANK_TEMP_BOUNDS_C,
    HPWH_COMPRESSOR_ELECTRICAL_INPUT_W, LEGACY_COP_REF_TANK_TEMP_C, LEGACY_COP_REF_WET_BULB_C,
    MIN_OPERABLE_COP, condenser_weighted_tank_temp, default_condenser_weights,
    fill_heat_injections,
};
use super::siting::{self, Siting};
use super::tank::{StratifiedTank, StratifiedTankConfig, TemperedDrawConfig, TemperedDrawInputs};
use super::wh_config::HeatPumpWaterHeaterConfig;
use super::{
    hysteresis_call, parse_usize, restored_tank_deadband_c, step_setpoint_c,
    tank_thermostat_update, weighted_average_tank_temp,
};
use crate::config::{constructor_equipment_id, equipment_id_from_config};
use crate::hvac::helpers::loop_id_from_config;

use super::{
    DEFAULT_CONDUCTIVITY_W_M_K, DEFAULT_MAX_TANK_TEMP_C, DEFAULT_SETPOINT_C,
    DEFAULT_TANK_DIAMETER_M, DEFAULT_TANK_HEIGHT_M, DEFAULT_TANK_VOLUME_M3, DEFAULT_UA_W_PER_K,
};

/// v3: the state no longer carries a ramp target setpoint (this type has
/// no setpoint ramp).
/// v5: added `last_nominal_draw_w`, the assembled base that un-scales the
/// checkpointed moment draw for the premise aggregate.
/// v6: added the fixture-draw and mains-temperature schedule-source
/// positions, so a restore continues both where the saved run left them.
/// v7: added the latched runtime usage multiplier.
const HPWH_CHECKPOINT_VERSION: u32 = 7;

/// The largest internal substep a coarse outer step is partitioned into.
/// A coarser `dt` is split into exact nanosecond-conserving substeps of at
/// most this length so an initially-off compressor can engage mid-step and
/// backup dispatch is re-evaluated throughout a coarse step. Driven strictly
/// by the `dt` passed to `step`, never by the environment's resolution.
const MAX_HPWH_SUBSTEP_NS: u128 = 300 * 1_000_000_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HpwhState {
    setpoint_c: f64,
    deadband_c: f64,
    compressor_on: bool,
    backup_on: bool,
    duty_cycle: f64,
    hp_duty_cycle: f64,
    er_duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    element_hp_control: ElementHpControlMode,
    tank_state: Vec<u8>,
    tank_avg_temp_c: f64,
    cop: f64,
    cap_mult: f64,
    electric_w: f64,
    /// The moment's assembled base (the compressor's, backup element's and
    /// fan/parasitic's pre-scaling draw), the pair to `electric_w`.
    last_nominal_draw_w: Option<f64>,
    reactive_power_var: f64,
    compressor_power_w: f64,
    backup_element_power_w: f64,
    zone_heat_extraction_w: f64,
    wall_sensible_gain_w: f64,
    unmet_load_w: f64,
    draw_flow_rate_kg_s: f64,
    /// Elapsed time (s) since compressor last turned on; `None` if currently off.
    compressor_on_since_s: Option<f64>,
    /// Elapsed time (s) since compressor last turned off; `None` if currently on.
    compressor_off_since_s: Option<f64>,
    // --- Minimum cycle time thresholds ---
    min_on_time_s: f64,
    min_off_time_s: f64,
    // --- Demand response state ---
    dr_level: DRLevel,
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    // --- Schedule-source position (the draws and cursors a restore
    // continues from) ---
    draw_source_state: Option<ScheduleSourceState>,
    mains_source_state: Option<ScheduleSourceState>,
    appliance_draw_source_state: Option<ScheduleSourceState>,
    runtime_usage_multiplier: f64,
}

pub struct HeatPumpWH {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    tank: StratifiedTank,
    thermostat_node: usize,
    /// Upper thermostat node used for the 3/4 weight in composite control temperature.
    ///
    /// OCHRE WaterHeater.py:592-593: HPWH control temperature is a weighted average
    /// of upper (3/4) and lower (1/4) nodes for better representation of usable energy.
    thermostat_upper_node: usize,
    condenser_node: usize,
    /// Fractional weights for distributing condenser heat across tank nodes.
    /// Must sum to a positive value; weights are normalized before use.
    condenser_node_weights: Vec<f64>,
    /// The step's heat injections, built in this persistent scratch (cleared,
    /// refilled): the condenser's per-node shares are known up front, so the
    /// buffer allocates once and the step's steady state pays nothing.
    heat_injections_scratch: Vec<(usize, f64)>,
    /// The tank setpoint; a control sets it at once (this type has no
    /// setpoint ramp).
    setpoint_c: f64,
    deadband_c: f64,
    /// The configured setpoint and deadband, which the release form restores.
    configured_setpoint_c: f64,
    configured_deadband_c: f64,
    /// The configured base tank UA and add-on jacket R-value, retained for
    /// resolved-parameter read-back.
    configured_ua_w_per_k: f64,
    configured_jacket_r_value_m2_k_w: Option<f64>,
    duty_cycle: f64,
    /// Per-component duty cycle override for compressor (1.0 = full, 0.0 = off).
    hp_duty_cycle: f64,
    /// Per-component duty cycle override for backup element (1.0 = full, 0.0 = off).
    er_duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    compressor_on: bool,
    backup_on: bool,
    compressor_power_w: f64,
    backup_element_power_w: f64,
    backup_enable_offset_c: f64,
    /// Resistance backup element efficiency (fraction).
    backup_efficiency: f64,
    cop_curve: BiquadraticCurve,
    /// The rated COP the assembly resolved: the config's COP times its
    /// performance adjustment, the anchor the curve's scale is computed
    /// against. Constant after init; the read-back reports it.
    rated_cop: f64,
    /// Scaling factor applied to the COP biquadratic output. With the default
    /// direct OCHRE convention this equals `cop_rated`; explicit normalization
    /// computes `cop_rated / active_curve(rated_conditions)`.
    /// Defaults to 1.0 before `init` resolves it.
    cop_scale: f64,
    /// When `false` (the default), the curve coefficients are an OCHRE-format
    /// direct multiplier on `cop_rated`: `cop_scale` is `cop_rated` with no
    /// re-normalisation. When `true`, `cop_scale` anchors the active curve
    /// (including the low-power cross-fade) to `cop_rated` at the legacy
    /// reference conditions.
    /// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py:637-640.
    cop_curve_is_normalized: bool,
    /// Tempering valve delivery temperature (°C) for hot draws (e.g. dishwasher).
    /// Maps to `hot_draw_temp_c` in the TMV logic. Typically 51.67°C (125°F);
    /// `None` means no valve present (defaults to tank setpoint).
    tempering_valve_setpoint_c: Option<f64>,
    /// Fixture delivery temperature for TMV blending (°C). Default 40.6°C.
    fixture_delivery_temp_c: f64,
    capacity_curve: BiquadraticCurve,
    /// Low-power COP curve endpoint retained for a blended selection. `None`
    /// for a standard selection or a full low-power replacement.
    /// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py line 470.
    low_power_cop_curve: Option<BiquadraticCurve>,
    /// Low-power capacity curve endpoint retained for a blended selection.
    /// `None` for a standard selection or a full low-power replacement.
    /// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py line 469.
    low_power_capacity_curve: Option<BiquadraticCurve>,
    /// The resolved standard/low-power curve selection the step evaluates.
    cop_curve_selection: CopCurveSelection,
    min_ambient_temp_c: f64,
    max_ambient_temp_c: f64,
    max_tank_temp_c: f64,
    /// Sensible heat ratio of zone-air cooling from evaporator.
    shr: f64,
    /// Fraction of waste heat that exits the building rather than entering the zone.
    lost_heat_fraction: f64,
    /// Evaporator fan power (W); runs whenever compressor is on.
    fan_power_w: f64,
    /// Standby parasitic power (W); drawn when compressor is off.
    parasitic_power_w: f64,
    /// The moment's nominal component draw of the most recent step (W, the
    /// compressor's, backup element's and fan/parasitic's pre-scaling sum
    /// at the reference voltage): the premise aggregate's weight for this
    /// unit, which un-scales the stepped draw through the assembled
    /// response it reports. `None` when the step drew nothing.
    last_nominal_draw_w: Option<f64>,
    /// Elapsed time since compressor last turned on (s); `None` when compressor is off.
    compressor_on_since_s: Option<f64>,
    /// Elapsed time since compressor last turned off (s); `None` when compressor is on.
    compressor_off_since_s: Option<f64>,
    /// Minimum compressor on-time (s) before an Off transition is allowed.
    min_on_time_s: f64,
    /// Minimum compressor off-time (s) before a restart is allowed.
    /// OCHRE does not implement this; added for realistic compressor cycling.
    min_off_time_s: f64,
    /// When true, the backup resistance element is disabled while the
    /// compressor is available. Compressor lockout (ambient out of range or
    /// performance curves inoperable) can still use an installed backup
    /// element.
    /// OCHRE WaterHeater.py:521: `if not self.hp_only_mode`.
    hp_only_mode: bool,
    /// Fraction of sensible zone heat gain that goes to interior wall surfaces
    /// rather than the zone air.  0.0 = all to zone air.
    /// OCHRE WaterHeater.py:483: `HPWH Wall Interaction Factor (-)`, default 0.5.
    wall_heat_fraction: f64,
    element_hp_control: ElementHpControlMode,
    loop_id: LoopId,
    fluid_type: FluidType,
    mains_temp_c: f64,
    draw_flow_rate_kg_s: f64,
    /// The tempered fixture draw's flow-rate source [kg/s], from its schedule
    /// column; `None` draws the configured constant.
    draw_flow_rate_source: Option<ScheduleSource>,
    /// The mains temperature's schedule source, read only when the weather
    /// carries no mains temperature.
    mains_temp_c_source: Option<ScheduleSource>,
    /// The wet appliances' untempered draw [kg/s], from its schedule column.
    appliance_draw_source: Option<ScheduleSource>,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// blended pf 0.97 (OCHRE lab value) applied to the total electric draw
    /// (compressor + backup element + fan/parasitic), whose real polynomial
    /// scales the draw at the bus voltage through the recorded deep-sag
    /// form; Q comes from `ZipLoad::reactive_var`.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    // --- Demand response state ---
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    dr_level: DRLevel,
    // Transient load fraction from LoadFraction control signal; reset each step.
    ctrl_load_fraction: f64,
    /// Latched runtime DHW usage multiplier (default 1.0).
    runtime_usage_multiplier: f64,
    /// The zone or no-zone location the heater sits in, resolved at init.
    siting: Siting,
    /// Tracks hourly/daily draw volumes for observer capture and invariant checks.
    draw_tracker: super::DrawVolumeTracker,
    /// Runtime warnings raised by continuity application, drained by the
    /// dwelling at replacement commit. Never checkpointed.
    warnings: Vec<Warning>,
    telemetry_caches: HeatPumpWhTelemetryCaches,
    /// The transient single-step evaporator-inlet cache: the active control
    /// pass resolves the inlet once and `step` reuses it when the
    /// psychrometric inputs are unchanged, keeping the timestep at one
    /// wet-bulb solve. Taken (emptied) at the start of `step` and reset by
    /// `init_typed`/`load_state`; never checkpointed.
    inlet_cache: Option<siting::CachedInlet>,
    /// One-shot guard for the curve-lockout warning, so a sustained inoperable
    /// curve warns once per run or restore rather than every step. Transient
    /// diagnostic state: reset in `init_typed` and `load_state`, never
    /// checkpointed.
    curve_lockout_warned: bool,
}

/// Slot caches for the heat pump water heater's per-step telemetry writes,
/// so a steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct HeatPumpWhTelemetryCaches {
    tank_avg_temp_c: TelemetrySlotCache,
    cop: TelemetrySlotCache,
    cap_mult: TelemetrySlotCache,
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    compressor_kw: TelemetrySlotCache,
    element_kw: TelemetrySlotCache,
    compressor_power_w: TelemetrySlotCache,
    backup_element_power_w: TelemetrySlotCache,
    zone_heat_extraction_w: TelemetrySlotCache,
    draw_flow_rate_kg_s: TelemetrySlotCache,
    wall_sensible_gain_w: TelemetrySlotCache,
    unmet_load_w: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
}

/// The once-per-outer-step inputs every substep shares: the resolved
/// evaporator inlet, the draw schedule readings, the duty fractions, and the
/// bus/ZIP multipliers. Resolving them once keeps each `ScheduleSource` cursor
/// at one advance per outer step and the bus lookups out of the loop.
#[derive(Clone, Copy)]
struct StepInvariants {
    inlet: AmbientAirTemps,
    wet_bulb_c: f64,
    appliance_draw_kg_s: f64,
    draw_flow_rate_kg_s: f64,
    total_draw_kg_s: f64,
    mains_temp_c: f64,
    tmv: TemperedDrawConfig,
    bus_voltage_pu: f64,
    motor_multiplier: f64,
    resistive_multiplier: f64,
    availability: BusAvailability,
    hp_duty: f64,
    er_duty: f64,
    shr: f64,
    keep_fraction: f64,
}

/// The per-substep values the outer aggregation consumes. Stack-only and
/// `Copy`: a substep never allocates to report its outcome.
#[derive(Clone, Copy, Default)]
struct SubstepOutcome {
    electric_power_w: f64,
    reactive_power_var: f64,
    switchover_unserved_w: f64,
    compressor_power_w: f64,
    backup_power_w: f64,
    nominal_component_w: f64,
    delivered_hp_w: f64,
    zone_heat_extraction_w: f64,
    sensible_to_zone_w: f64,
    sensible_to_wall_w: f64,
    latent_gain_w: f64,
    unmet_load_w: f64,
    applied_skin_loss_w: f64,
    draw_outlet_temp_c: f64,
    draw_volume_l: f64,
    cop: f64,
    cap_mult: f64,
}

/// The committed outer-step values: a single substep's own values on the fast
/// path, or the duration-weighted outer averages on the partitioned path.
#[derive(Clone, Copy, Default)]
struct OuterOutcome {
    electric_power_w: f64,
    reactive_power_var: f64,
    switchover_unserved_w: f64,
    compressor_power_w: f64,
    backup_power_w: f64,
    nominal_component_w: f64,
    zone_heat_extraction_w: f64,
    sensible_to_zone_w: f64,
    sensible_to_wall_w: f64,
    latent_gain_w: f64,
    unmet_load_w: f64,
    skin_loss_w: f64,
    total_draw_kg_s: f64,
    supply_temp_c: f64,
    mains_temp_c: f64,
    draw_volume_l: f64,
    cop: f64,
    cap_mult: f64,
}

impl OuterOutcome {
    /// The outer outcome of a single substep: its own values, with the tank's
    /// own post-mixing skin loss and the invariant draw readings carried
    /// through unchanged.
    fn from_single(
        substep: &SubstepOutcome,
        invariants: &StepInvariants,
        tank_skin_loss_w: f64,
    ) -> Self {
        Self {
            electric_power_w: substep.electric_power_w,
            reactive_power_var: substep.reactive_power_var,
            switchover_unserved_w: substep.switchover_unserved_w,
            compressor_power_w: substep.compressor_power_w,
            backup_power_w: substep.backup_power_w,
            nominal_component_w: substep.nominal_component_w,
            zone_heat_extraction_w: substep.zone_heat_extraction_w,
            sensible_to_zone_w: substep.sensible_to_zone_w,
            sensible_to_wall_w: substep.sensible_to_wall_w,
            latent_gain_w: substep.latent_gain_w,
            unmet_load_w: substep.unmet_load_w,
            skin_loss_w: tank_skin_loss_w,
            total_draw_kg_s: invariants.total_draw_kg_s,
            supply_temp_c: substep.draw_outlet_temp_c,
            mains_temp_c: invariants.mains_temp_c,
            draw_volume_l: substep.draw_volume_l,
            cop: substep.cop,
            cap_mult: substep.cap_mult,
        }
    }
}

/// Joules-over-`dt` accumulator for a partitioned outer step. Every channel is
/// a `power_w * dt_sub_s` sum divided once by the outer `dt_s` at the end, so
/// the outer value is the exact duration-weighted average of the substeps.
#[derive(Clone, Copy, Default)]
struct SubstepAccumulator {
    electric_j: f64,
    reactive_j: f64,
    switchover_j: f64,
    compressor_j: f64,
    backup_j: f64,
    nominal_j: f64,
    delivered_hp_j: f64,
    zone_heat_extraction_j: f64,
    sensible_zone_j: f64,
    sensible_wall_j: f64,
    latent_j: f64,
    unmet_load_j: f64,
    skin_loss_j: f64,
    cop_weighted_s: f64,
    cap_mult_weighted_s: f64,
    cap_mult_on_s: f64,
    hp_on_s: f64,
    supply_temp_weighted_s: f64,
    draw_volume_l: f64,
}

impl SubstepAccumulator {
    fn add(&mut self, outcome: &SubstepOutcome, dt_sub_s: f64) {
        self.electric_j += outcome.electric_power_w * dt_sub_s;
        self.reactive_j += outcome.reactive_power_var * dt_sub_s;
        self.switchover_j += outcome.switchover_unserved_w * dt_sub_s;
        self.compressor_j += outcome.compressor_power_w * dt_sub_s;
        self.backup_j += outcome.backup_power_w * dt_sub_s;
        self.nominal_j += outcome.nominal_component_w * dt_sub_s;
        self.delivered_hp_j += outcome.delivered_hp_w * dt_sub_s;
        self.zone_heat_extraction_j += outcome.zone_heat_extraction_w * dt_sub_s;
        self.sensible_zone_j += outcome.sensible_to_zone_w * dt_sub_s;
        self.sensible_wall_j += outcome.sensible_to_wall_w * dt_sub_s;
        self.latent_j += outcome.latent_gain_w * dt_sub_s;
        self.unmet_load_j += outcome.unmet_load_w * dt_sub_s;
        self.skin_loss_j += outcome.applied_skin_loss_w * dt_sub_s;
        self.cop_weighted_s += outcome.cop * dt_sub_s;
        self.cap_mult_weighted_s += outcome.cap_mult * dt_sub_s;
        if outcome.compressor_power_w > 0.0 {
            self.cap_mult_on_s += outcome.cap_mult * dt_sub_s;
            self.hp_on_s += dt_sub_s;
        }
        self.supply_temp_weighted_s += outcome.draw_outlet_temp_c * dt_sub_s;
        self.draw_volume_l += outcome.draw_volume_l;
    }

    /// The outer outcome: the effective COP is delivered heat-pump heat over
    /// compressor electricity (the unclamped ratio clamped to the telemetry
    /// band), while an idle compressor reports the duration-weighted curve
    /// value. `cap_mult` averages over the substeps the compressor drew in.
    fn finish(&self, dt_s: f64, invariants: &StepInvariants) -> OuterOutcome {
        let cop = if self.compressor_j > 0.0 {
            (self.delivered_hp_j / self.compressor_j).clamp(0.0, 8.0)
        } else {
            self.cop_weighted_s / dt_s
        };
        let cap_mult = if self.hp_on_s > 0.0 {
            self.cap_mult_on_s / self.hp_on_s
        } else {
            self.cap_mult_weighted_s / dt_s
        };
        OuterOutcome {
            electric_power_w: self.electric_j / dt_s,
            reactive_power_var: self.reactive_j / dt_s,
            switchover_unserved_w: self.switchover_j / dt_s,
            compressor_power_w: self.compressor_j / dt_s,
            backup_power_w: self.backup_j / dt_s,
            nominal_component_w: self.nominal_j / dt_s,
            zone_heat_extraction_w: self.zone_heat_extraction_j / dt_s,
            sensible_to_zone_w: self.sensible_zone_j / dt_s,
            sensible_to_wall_w: self.sensible_wall_j / dt_s,
            latent_gain_w: self.latent_j / dt_s,
            unmet_load_w: self.unmet_load_j / dt_s,
            skin_loss_w: self.skin_loss_j / dt_s,
            total_draw_kg_s: invariants.total_draw_kg_s,
            supply_temp_c: self.supply_temp_weighted_s / dt_s,
            mains_temp_c: invariants.mains_temp_c,
            draw_volume_l: self.draw_volume_l,
            cop,
            cap_mult,
        }
    }
}

/// The resolved COP/capacity curve pair for a heat pump water heater.
///
/// HARES cross-fades a standard and a low-power (120 V) biquadratic curve pair
/// by UEF; a full replacement collapses to the low-power pair so the per-step
/// evaluation branches once on this selection instead of overloading a blend
/// weight.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CopCurveSelection {
    /// The standard curve pair (`cop_curve` / `capacity_curve`).
    Standard,
    /// A standard/low-power cross-fade by `weight` in `(0, 1)`.
    Blended { weight: f64 },
    /// The low-power pair, already swapped into the standard fields.
    LowPower,
}

impl CopCurveSelection {
    /// The diagnostic label the `observe` log reports.
    #[cfg(feature = "observe")]
    fn label(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Blended { .. } => "blended",
            Self::LowPower => "low_power",
        }
    }

    /// The cross-fade weight: 0 for standard, 1 for pure low-power.
    #[cfg(feature = "observe")]
    fn blend_weight(self) -> f64 {
        match self {
            Self::Standard => 0.0,
            Self::Blended { weight } => weight,
            Self::LowPower => 1.0,
        }
    }
}

/// Why the compressor's performance curves are inoperable at the current
/// `(wet_bulb_c, condenser_temp_c)` operating point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CurveLockoutReason {
    CopBelowMinimum,
    NonFiniteCop,
    NonPositiveCapacity,
    NonFiniteCapacity,
}

impl CurveLockoutReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::CopBelowMinimum => "cop_below_minimum",
            Self::NonFiniteCop => "non_finite_cop",
            Self::NonPositiveCapacity => "nonpositive_capacity",
            Self::NonFiniteCapacity => "non_finite_capacity",
        }
    }
}

/// Classify whether `(cop_raw, cap_raw)` makes the compressor inoperable.
///
/// Single source of truth shared by control lockout and step physics: locks
/// out on non-finite COP, COP below [`MIN_OPERABLE_COP`], non-finite capacity,
/// or nonpositive capacity.
fn curve_lockout_reason(cop_raw: f64, cap_raw: f64) -> Option<CurveLockoutReason> {
    if !cop_raw.is_finite() {
        Some(CurveLockoutReason::NonFiniteCop)
    } else if cop_raw < MIN_OPERABLE_COP {
        Some(CurveLockoutReason::CopBelowMinimum)
    } else if !cap_raw.is_finite() {
        Some(CurveLockoutReason::NonFiniteCapacity)
    } else if cap_raw <= 0.0 {
        Some(CurveLockoutReason::NonPositiveCapacity)
    } else {
        None
    }
}

/// The single restorable `OperatingMode` derivation shared by `step` and
/// `load_state`.
///
/// The physical `(compressor_on, backup_on)` dispatch flags are widened by any
/// nonzero reported component draw, then resolved against the reported
/// electric flow. A partitioned step keeps its final-substep dispatch flags
/// while its aggregated draws may cover earlier substeps, so the draw is what
/// names the mode the step actually delivered.
fn aggregate_operating_mode(
    compressor_on: bool,
    backup_on: bool,
    compressor_power_w: f64,
    backup_power_w: f64,
    electric_power_w: f64,
) -> OperatingMode {
    let compressor = compressor_on || compressor_power_w > 0.0;
    let backup = backup_on || backup_power_w > 0.0;
    match (compressor, backup) {
        (true, true) => OperatingMode::HeatingHPAndER,
        (true, false) => OperatingMode::HeatPumpWH,
        (false, true) => OperatingMode::BackupElement,
        (false, false) => OperatingMode::Off,
    }
    .resolve_idle(electric_power_w > 0.0, None)
}

/// The telemetry code for a resolved [`OperatingMode`]: 1 heat pump, 2 backup
/// element, 3 both, 0 otherwise (including the resolved idle variants).
fn operating_mode_telemetry_code(mode: OperatingMode) -> f64 {
    match mode {
        OperatingMode::HeatPumpWH => 1.0,
        OperatingMode::BackupElement => 2.0,
        OperatingMode::HeatingHPAndER => 3.0,
        _ => 0.0,
    }
}

/// Partition `dt` into the exact nanosecond-conserving substeps of at most
/// [`MAX_HPWH_SUBSTEP_NS`].
///
/// Returns `(n, base_ns, rem_ns)`: substep `k` spans `base_ns + 1` nanoseconds
/// for `k < rem_ns` and `base_ns` otherwise, so the `n` substeps sum to `dt`
/// exactly. A step of at most the ceiling returns a single substep; a zero
/// step returns none. A substep count not representable as a `usize` (a
/// 32-bit target facing an extreme step) fails closed rather than truncating.
fn partition_substeps(dt: Duration, equipment_name: &str) -> crate::Result<(usize, u128, u128)> {
    let total_ns = dt.as_nanos();
    if total_ns == 0 {
        return Ok((0, 0, 0));
    }
    let n_u128 = total_ns.div_ceil(MAX_HPWH_SUBSTEP_NS);
    let n = usize::try_from(n_u128).map_err(|_| {
        HaresError::Equipment(format!(
            "{equipment_name}: a {total_ns} ns step partitions into {n_u128} substeps, \
             exceeding usize"
        ))
    })?;
    Ok((n, total_ns / n_u128, total_ns % n_u128))
}

/// Evaluate a biquadratic curve at `(wet_bulb_c, tank_temp_c)`, cross-fading
/// toward its low-power pair for a blended selection.
///
/// A blended selection requires the low-power curve: a missing pair is a
/// construction invariant violation, not a silent fallback to the standard
/// curve.
fn blended_curve_value(
    standard: &BiquadraticCurve,
    low_power: Option<&BiquadraticCurve>,
    selection: CopCurveSelection,
    wet_bulb_c: f64,
    tank_temp_c: f64,
) -> f64 {
    let standard_value = standard.evaluate(wet_bulb_c, tank_temp_c);
    match selection {
        CopCurveSelection::Blended { weight } => {
            let low_power =
                low_power.expect("the low-power curve is set for a blended curve selection");
            (1.0 - weight) * standard_value + weight * low_power.evaluate(wet_bulb_c, tank_temp_c)
        }
        CopCurveSelection::Standard | CopCurveSelection::LowPower => standard_value,
    }
}

/// Parse an `element_hp_control_mode` override (case/whitespace-insensitive).
///
/// An unrecognised value is a configuration error, not silently
/// `MutuallyExclusive`: the mode decides whether backup elements can run
/// alongside the compressor.
fn parse_element_hp_control_mode(mode: Option<&str>) -> Result<ElementHpControlMode, HaresError> {
    let Some(s) = mode else {
        return Ok(ElementHpControlMode::MutuallyExclusive);
    };
    match crate::config::normalize_config_name(s).as_str() {
        "simultaneous" => Ok(ElementHpControlMode::Simultaneous),
        "mutuallyexclusive" => Ok(ElementHpControlMode::MutuallyExclusive),
        _ => Err(HaresError::Equipment(format!(
            "invalid element_hp_control_mode '{s}': expected Simultaneous or MutuallyExclusive \
             (case/whitespace/underscore-insensitive)"
        ))),
    }
}

impl HeatPumpWH {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let siting = Siting::from_constructor_config(&config);
        // Pre-init placeholder: init requires the config's loop id (the
        // allocator's assignment) and re-declares the ports from it.
        let loop_id = loop_id_from_config(&config, &["loop_id", "dhw_loop_id"]).unwrap_or_default();
        let n_nodes = parse_usize(config.get_f64("tank_nodes"))
            .unwrap_or(6)
            .clamp(1, 12);
        let thermostat_node = parse_usize(config.get_f64("thermostat_node"))
            .unwrap_or(n_nodes - 1)
            .min(n_nodes - 1);
        let condenser_node = parse_usize(config.get_f64("condenser_node"))
            .unwrap_or(n_nodes / 2)
            .min(n_nodes - 1);

        let (condenser_node_weights, heat_injections_scratch) = condenser_layout(n_nodes);

        let tank = StratifiedTank::new(StratifiedTankConfig {
            n_nodes,
            height_m: DEFAULT_TANK_HEIGHT_M,
            diameter_m: DEFAULT_TANK_DIAMETER_M,
            ua_w_per_k: DEFAULT_UA_W_PER_K,
            conductivity_w_m_k: DEFAULT_CONDUCTIVITY_W_M_K,
            initial_temp_c: DEFAULT_SETPOINT_C,
            element_nodes: [Some(condenser_node), Some(thermostat_node)],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })
        .expect("default HPWH tank config must be valid");

        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::WATER_HEATING,
                equipment_type: Cow::Borrowed("Heat Pump Water Heater"),
                zone: siting.zone(),
                fuel: FuelType::Electric,
                stage: ExecutionStage::Thermal,
                control_capabilities: ControlCapabilities::THERMAL_SETPOINT
                    | ControlCapabilities::DUTY_CYCLE
                    | ControlCapabilities::MODE_OVERRIDE
                    | ControlCapabilities::LOAD_FRACTION
                    | ControlCapabilities::POWER_LIMIT
                    | ControlCapabilities::DEMAND_RESPONSE
                    | ControlCapabilities::USAGE_MULTIPLIER,
                core_capabilities: CoreCapabilities::ELECTRIC
                    | CoreCapabilities::REACTIVE
                    | CoreCapabilities::HAS_MODE,
                telemetry_fields: telemetry_fields(n_nodes),
                zone_type: None,
            },
            ports: siting::storage_ports(&[PortDeclaration::electrical()], &siting, loop_id),
            telemetry: {
                let mut t = default_telemetry();
                tank.register_node_telemetry(&mut t);
                t
            },
            core_output: CoreOutput::default(),
            tank,
            thermostat_node,
            thermostat_upper_node: 0,
            condenser_node,
            condenser_node_weights,
            heat_injections_scratch,
            setpoint_c: DEFAULT_SETPOINT_C,
            deadband_c: DEFAULT_DEADBAND_C,
            configured_setpoint_c: DEFAULT_SETPOINT_C,
            configured_deadband_c: DEFAULT_DEADBAND_C,
            configured_ua_w_per_k: DEFAULT_UA_W_PER_K,
            configured_jacket_r_value_m2_k_w: None,
            duty_cycle: 1.0,
            hp_duty_cycle: 1.0,
            er_duty_cycle: 1.0,
            mode_override: None,
            compressor_on: false,
            backup_on: false,
            compressor_power_w: DEFAULT_COMPRESSOR_POWER_W,
            backup_element_power_w: DEFAULT_BACKUP_ELEMENT_POWER_W,
            backup_enable_offset_c: DEFAULT_BACKUP_ENABLE_OFFSET_C,
            backup_efficiency: DEFAULT_BACKUP_EFFICIENCY,
            cop_curve: BiquadraticCurve {
                coeffs: DEFAULT_COP_CURVE,
                x1_bounds: DEFAULT_INLET_WET_BULB_BOUNDS_C,
                x2_bounds: DEFAULT_TANK_TEMP_BOUNDS_C,
                warn_on_clamp: false,
                output_min: None,
                output_max: None,
            },
            cop_scale: 1.0,
            cop_curve_is_normalized: false,
            rated_cop: DEFAULT_RATED_COP,
            tempering_valve_setpoint_c: None,
            fixture_delivery_temp_c: super::DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            capacity_curve: BiquadraticCurve {
                coeffs: DEFAULT_CAPACITY_CURVE,
                x1_bounds: DEFAULT_INLET_WET_BULB_BOUNDS_C,
                x2_bounds: DEFAULT_TANK_TEMP_BOUNDS_C,
                warn_on_clamp: false,
                output_min: Some(0.0),
                output_max: None,
            },
            low_power_cop_curve: None,
            low_power_capacity_curve: None,
            cop_curve_selection: CopCurveSelection::Standard,
            min_ambient_temp_c: DEFAULT_MIN_AMBIENT_TEMP_C,
            max_ambient_temp_c: DEFAULT_MAX_AMBIENT_TEMP_C,
            max_tank_temp_c: DEFAULT_MAX_TANK_TEMP_C,
            shr: DEFAULT_SHR,
            lost_heat_fraction: DEFAULT_LOST_HEAT_FRACTION,
            fan_power_w: DEFAULT_FAN_POWER_W,
            parasitic_power_w: DEFAULT_PARASITIC_POWER_W,
            last_nominal_draw_w: None,
            compressor_on_since_s: None,
            compressor_off_since_s: None,
            min_on_time_s: DEFAULT_MIN_ON_TIME_S,
            min_off_time_s: 0.0,
            hp_only_mode: false,
            wall_heat_fraction: 0.0,
            element_hp_control: ElementHpControlMode::default(),
            loop_id,
            fluid_type: FluidType::Water,
            mains_temp_c: 10.0,
            draw_flow_rate_kg_s: 0.0,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_source: None,
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            dr_setpoint_offset_c: 0.0,
            dr_load_fraction: 1.0,
            dr_duration_remaining_s: None,
            dr_level: DRLevel::Normal,
            ctrl_load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            siting,
            draw_tracker: super::DrawVolumeTracker::new(),
            warnings: Vec::new(),
            telemetry_caches: HeatPumpWhTelemetryCaches::default(),
            inlet_cache: None,
            curve_lockout_warned: false,
        }
    }

    /// Evaluate the active COP curve at `(wet_bulb_c, tank_temp_c)`.
    ///
    /// A blended selection cross-fades the standard and low-power pairs; the
    /// standard and pure low-power selections both evaluate `self.cop_curve`
    /// (the pure low-power selection already replaced it).
    fn active_cop_at(&self, wet_bulb_c: f64, tank_temp_c: f64) -> f64 {
        blended_curve_value(
            &self.cop_curve,
            self.low_power_cop_curve.as_ref(),
            self.cop_curve_selection,
            wet_bulb_c,
            tank_temp_c,
        )
    }

    /// Evaluate the active capacity curve at `(wet_bulb_c, tank_temp_c)`.
    fn active_capacity_at(&self, wet_bulb_c: f64, tank_temp_c: f64) -> f64 {
        blended_curve_value(
            &self.capacity_curve,
            self.low_power_capacity_curve.as_ref(),
            self.cop_curve_selection,
            wet_bulb_c,
            tank_temp_c,
        )
    }

    /// Composite thermostat temperature: 3/4 upper node + 1/4 lower node.
    ///
    /// OCHRE WaterHeater.py:592-593: HPWH control temperature is a weighted average
    /// of upper (3/4) and lower (1/4) nodes, representing usable energy better than
    /// a single-node sensor.
    fn control_temp_c(&self) -> f64 {
        let temps = self.tank.node_temps();
        let t_upper = temps[self.thermostat_upper_node];
        let t_lower = temps[self.thermostat_node];
        0.75 * t_upper + 0.25 * t_lower
    }

    fn effective_setpoint_c(&self, env: &EnvironmentState) -> f64 {
        // The freeze protection: a period zeroing the water_heater row
        // holds the tank at 2 C, not off, so standby losses continue.
        step_setpoint_c(env, self.setpoint_c + self.dr_setpoint_offset_c)
    }

    fn call_for_heat(&self, env: &EnvironmentState) -> bool {
        hysteresis_call(
            self.control_temp_c(),
            self.effective_setpoint_c(env),
            self.deadband_c,
            self.compressor_on || self.backup_on,
        )
    }

    /// The condenser-weighted tank temperature the COP and capacity curves
    /// evaluate at: the lower-tank water the condenser actually heats.
    fn condenser_temp_c(&self) -> f64 {
        condenser_weighted_tank_temp(self.tank.node_temps(), &self.condenser_node_weights)
    }

    /// The raw (pre-clamp) COP the active curve produces at
    /// `(wet_bulb_c, condenser_temp_c)`, scaled by `cop_scale`.
    fn evaluate_cop_raw(&self, wet_bulb_c: f64, condenser_temp_c: f64) -> f64 {
        self.active_cop_at(wet_bulb_c, condenser_temp_c) * self.cop_scale
    }

    /// Resolve the evaporator inlet for this step through the transient
    /// single-step cache, reusing the active control pass's solve when the
    /// psychrometric inputs are unchanged.
    fn resolve_inlet(&mut self, env: &EnvironmentState) -> crate::Result<AmbientAirTemps> {
        self.siting
            .inlet_air_cached(env, &self.descriptor.name, &mut self.inlet_cache)
    }

    /// The committing control transition, with the evaporator inlet optionally
    /// already resolved by the caller. `step` passes the inlet it read, so the
    /// timestep runs the wet-bulb solve once; a `None` inlet resolves through
    /// the transient single-step cache.
    fn update_control_with_inlet(
        &mut self,
        env: &EnvironmentState,
        precomputed_inlet: Option<AmbientAirTemps>,
    ) -> OperatingMode {
        // Safety cutout: force off if ANY node is non-finite or exceeds the
        // maximum tank temperature. A high-limit aquastat/thermal fuse responds
        // to the hottest point in the tank.
        let high_limit_tripped = self
            .tank
            .node_temps()
            .iter()
            .any(|&temp| !temp.is_finite() || temp > self.max_tank_temp_c);
        if high_limit_tripped {
            self.compressor_on = false;
            self.backup_on = false;
            return OperatingMode::Off;
        }

        // DR GridEmergency: full load shed.
        if self.dr_load_fraction <= 0.0 {
            self.compressor_on = false;
            self.backup_on = false;
            return OperatingMode::Off;
        }

        // Grid outage (de-energized bus): compressor and backup element have no
        // supply power, so no heat can be pumped or dissipated into the tank.
        // Gating here (the root of dispatch) keeps the energy balance
        // consistent: previously only the *reported* electric draw was zeroed
        // while the tank still received full compressor/element heat.
        // On/off timers keep advancing in `step`, so min-off-time is honoured
        // naturally when the grid is restored.
        if !env.grid.bus_energized(self.electrical_bus_id()) {
            self.compressor_on = false;
            self.backup_on = false;
            return OperatingMode::Off;
        }

        let call_for_heat = self.call_for_heat(env) && self.duty_cycle > 0.0;
        // An unresolvable inlet keeps the compressor off here; `step` reads
        // the same inlet first and fails the step with the reason.
        let ambient_in_range = self
            .siting
            .dry_bulb_c(env, &self.descriptor.name)
            .is_ok_and(|ambient_c| {
                ambient_c >= self.min_ambient_temp_c && ambient_c <= self.max_ambient_temp_c
            });
        // Minimum on/off-time guards.
        let min_off_elapsed = self
            .compressor_off_since_s
            .is_none_or(|t| t >= self.min_off_time_s);
        let min_on_elapsed = self
            .compressor_on_since_s
            .is_none_or(|t| t >= self.min_on_time_s);

        // The backup element is usable only when the unit has one. A
        // backup-less unit (`backup_element_power_w == 0.0`, e.g. a 120 V
        // heat-pump-only model) must never enter phantom BackupElement mode.
        let has_backup_element = self.backup_element_power_w > 0.0;
        // hp_only_mode disables the backup element while the compressor is
        // available. OCHRE WaterHeater.py:521: `if not self.hp_only_mode`.
        let backup_allowed = !self.hp_only_mode && has_backup_element;
        // When the compressor is locked out (ambient out of range or curves
        // inoperable) an available backup element is the only heat source
        // (OCHRE WaterHeater.py:617-620). hp_only_mode does not deny it here.
        let backup_allowed_lockout = has_backup_element;
        let below_backup_threshold =
            self.control_temp_c() <= self.effective_setpoint_c(env) - self.backup_enable_offset_c;
        // Backup is wanted only while the tank is at or below the backup
        // threshold; once it starts under MutuallyExclusive it latches to the
        // setpoint.
        let want_backup = call_for_heat && below_backup_threshold && backup_allowed;

        // Whether the compressor is actually requested or held on under the
        // current demand and override (ignoring curve operability). Evaluating
        // curves only on this predicate avoids wet-bulb solves on idle,
        // override-off, and backup-only passes, and ensures the one-shot
        // curve-lockout warning fires strictly on an actual curve lockout.
        let compressor_requested = match self.mode_override {
            Some(OperatingMode::Off)
            | Some(OperatingMode::BackupElement)
            | Some(OperatingMode::HeatingER) => false,
            Some(OperatingMode::HeatPumpWH)
            | Some(OperatingMode::HeatingHP)
            | Some(OperatingMode::HeatingHPAndER) => call_for_heat && min_off_elapsed,
            _ => match self.element_hp_control {
                ElementHpControlMode::MutuallyExclusive => {
                    match (self.compressor_on, self.backup_on) {
                        (true, true) => !want_backup && call_for_heat,
                        (true, false) => {
                            !(want_backup && min_on_elapsed) && (call_for_heat || !min_on_elapsed)
                        }
                        (false, true) => call_for_heat && !backup_allowed,
                        (false, false) => {
                            call_for_heat
                                && !want_backup
                                && (min_off_elapsed || backup_allowed_lockout)
                        }
                    }
                }
                ElementHpControlMode::Simultaneous => {
                    (call_for_heat && (min_off_elapsed || backup_allowed_lockout))
                        || (self.compressor_on && !min_on_elapsed)
                }
            },
        };

        // The compressor's performance curves are usable only when
        // `curve_lockout_reason(cop_raw, cap_raw)` is `None` (finite COP >=
        // MIN_OPERABLE_COP and finite capacity > 0).
        let mut curve_lockout = None;
        let curves_operable = if ambient_in_range && compressor_requested {
            let inlet = match precomputed_inlet {
                Some(inlet) => Some(inlet),
                None => self.resolve_inlet(env).ok(),
            };
            match inlet {
                Some(inlet) => {
                    let condenser_temp_c = self.condenser_temp_c();
                    let cop_raw = self.evaluate_cop_raw(inlet.wet_bulb_c, condenser_temp_c);
                    let cap_raw = self.active_capacity_at(inlet.wet_bulb_c, condenser_temp_c);
                    if let Some(reason) = curve_lockout_reason(cop_raw, cap_raw) {
                        curve_lockout =
                            Some((reason, inlet.wet_bulb_c, condenser_temp_c, cop_raw, cap_raw));
                        false
                    } else {
                        true
                    }
                }
                None => false,
            }
        } else {
            true
        };
        if let Some((reason, wet_bulb_c, condenser_temp_c, cop_raw, cap_raw)) = curve_lockout
            && !self.curve_lockout_warned
        {
            self.curve_lockout_warned = true;
            let cap_mult = if cap_raw.is_finite() {
                cap_raw.max(0.0)
            } else {
                0.0
            };
            tracing::warn!(
                equipment = %self.descriptor.name,
                reason = reason.as_str(),
                wet_bulb_c,
                condenser_temp_c,
                cop_raw,
                cap_raw,
                cap_mult,
                "HPWH performance curves are inoperable; compressor is locked out"
            );
        }
        // An inoperable curve output is treated identically to an out-of-range
        // ambient: both lock the compressor out and hand off to an installed
        // backup.
        let compressor_available = ambient_in_range && curves_operable;

        match self.mode_override {
            Some(OperatingMode::Off) => {
                self.compressor_on = false;
                self.backup_on = false;
            }
            Some(OperatingMode::HeatPumpWH) | Some(OperatingMode::HeatingHP) => {
                // Respect mode override but still apply the compressor lockout
                // and min-off-time.
                self.compressor_on = call_for_heat && compressor_available && min_off_elapsed;
                self.backup_on = false;
            }
            Some(OperatingMode::BackupElement) | Some(OperatingMode::HeatingER) => {
                self.compressor_on = false;
                self.backup_on = call_for_heat && backup_allowed;
            }
            Some(OperatingMode::HeatingHPAndER) => {
                self.compressor_on = call_for_heat && compressor_available && min_off_elapsed;
                self.backup_on = call_for_heat && backup_allowed;
            }
            _ => {
                if !compressor_available {
                    // Outside the operating envelope (ambient or curves):
                    // compressor locked out, backup element only.
                    self.compressor_on = false;
                    self.backup_on = call_for_heat && backup_allowed_lockout;
                } else {
                    match self.element_hp_control {
                        ElementHpControlMode::MutuallyExclusive => {
                            // Idempotent transition table over the current
                            // (compressor, backup) state. It is evaluated once
                            // per control pass and must settle to the same
                            // state on repeated calls with unchanged inputs.
                            match (self.compressor_on, self.backup_on) {
                                (true, true) => {
                                    // Both forced on (e.g. releasing an
                                    // override): enforce mutual exclusion,
                                    // preferring backup when it is wanted.
                                    self.backup_on = want_backup;
                                    self.compressor_on = !self.backup_on && call_for_heat;
                                }
                                (true, false) => {
                                    // Compressor running: hand over to backup at
                                    // the threshold once its minimum on-time has
                                    // elapsed, else hold through the minimum
                                    // on-time.
                                    if want_backup && min_on_elapsed {
                                        self.compressor_on = false;
                                        self.backup_on = true;
                                    } else {
                                        self.compressor_on = call_for_heat || !min_on_elapsed;
                                        self.backup_on = false;
                                    }
                                }
                                (false, true) => {
                                    // Backup running: latch to the setpoint,
                                    // running until the call for heat clears or
                                    // backup becomes disallowed.
                                    self.compressor_on = false;
                                    self.backup_on = call_for_heat && backup_allowed;
                                }
                                (false, false) => {
                                    // Neither running: start backup directly at
                                    // or below the threshold, else start the
                                    // compressor once its minimum off-time has
                                    // elapsed.
                                    if want_backup {
                                        self.compressor_on = false;
                                        self.backup_on = true;
                                    } else {
                                        self.compressor_on = call_for_heat && min_off_elapsed;
                                        self.backup_on = false;
                                    }
                                }
                            }
                        }
                        ElementHpControlMode::Simultaneous => {
                            // Enforce min-on-time when compressor is running.
                            self.compressor_on = (call_for_heat && min_off_elapsed)
                                || (self.compressor_on && !min_on_elapsed);
                            self.backup_on =
                                call_for_heat && below_backup_threshold && backup_allowed;
                        }
                    }
                }
            }
        }

        match (self.compressor_on, self.backup_on) {
            (true, true) => OperatingMode::HeatingHPAndER,
            (true, false) => OperatingMode::HeatPumpWH,
            (false, true) => OperatingMode::BackupElement,
            (false, false) => OperatingMode::Off,
        }
    }

    /// Resolve the constant-input invariants every substep of one outer step
    /// shares: the duty fractions, the three draw schedule readings, the TMV
    /// configuration, and the bus/ZIP multipliers. None depend on the tank or
    /// the compressor state, so resolving them once both hoists them out of the
    /// substep loop and advances each `ScheduleSource` cursor exactly once.
    fn resolve_step_invariants(
        &mut self,
        env: &EnvironmentState,
        inlet: AmbientAirTemps,
    ) -> crate::Result<StepInvariants> {
        let base_fraction =
            (self.duty_cycle * self.dr_load_fraction * self.ctrl_load_fraction).clamp(0.0, 1.0);
        let hp_duty = (base_fraction * self.hp_duty_cycle).clamp(0.0, 1.0);
        let er_duty = (base_fraction * self.er_duty_cycle).clamp(0.0, 1.0);

        let appliance_draw_kg_s = self
            .appliance_draw_source
            .as_mut()
            .map(|source| {
                source
                    .value_at(env)
                    .map_err(|err| {
                        HaresError::Equipment(format!("{}: {err}", self.descriptor.name))
                    })
                    .map(|v| v.max(0.0))
            })
            .transpose()?
            .unwrap_or(0.0);
        // The per-step mains temperature and tempered fixture draw, resolved
        // from the schedule sources beside the appliance draw. The mains
        // temperature follows the weather when it is finite, so it tracks the
        // year rather than freezing at the init value.
        let draw_flow_rate_source = self.draw_flow_rate_source.as_mut();
        let mains_temp_c_source = self.mains_temp_c_source.as_mut();
        let (mains_temp_c, draw_flow_rate_kg_s) = super::resolve_storage_step_inputs(
            env,
            &self.descriptor.name,
            self.mains_temp_c,
            self.draw_flow_rate_kg_s,
            draw_flow_rate_source,
            mains_temp_c_source,
        )?;
        let draws = super::scale_dhw_draws(
            &self.descriptor.name,
            draw_flow_rate_kg_s,
            appliance_draw_kg_s,
            self.runtime_usage_multiplier,
        )?;
        let appliance_draw_kg_s = draws.appliance_kg_s;
        let draw_flow_rate_kg_s = draws.fixture_kg_s;
        let total_draw_kg_s = draws.total_kg_s;
        let hot_draw_temp_c = self.tempering_valve_setpoint_c.unwrap_or(self.setpoint_c);
        let tmv = TemperedDrawConfig {
            tempered_draw_temp_c: self.fixture_delivery_temp_c,
            hot_draw_temp_c,
            setpoint_temp_c: self.setpoint_c,
        };

        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the unit's motor draw evaluates the unit row
        // (the OCHRE whole-unit HPWH row) at the ACTUAL bus voltage; the
        // backup element evaluates the impedance share, P = V²/R.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let motor_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        let v_norm = bus_voltage_pu / self.zip.v0;
        let resistive_multiplier = v_norm * v_norm;
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the compressor, backup element, fan, and
        // the heat they deliver to the tank run for the energized fraction.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());

        let wet_bulb_c = inlet.wet_bulb_c;
        // The evaporator's moisture removal scales the compressor's zone heat
        // split; a dry evaporator condenses nothing.
        let shr = if (inlet.dry_bulb_c - wet_bulb_c) > 0.1 {
            self.shr
        } else {
            1.0
        };
        let keep_fraction = 1.0 - self.lost_heat_fraction;

        Ok(StepInvariants {
            inlet,
            wet_bulb_c,
            appliance_draw_kg_s,
            draw_flow_rate_kg_s,
            total_draw_kg_s,
            mains_temp_c,
            tmv,
            bus_voltage_pu,
            motor_multiplier,
            resistive_multiplier,
            availability,
            hp_duty,
            er_duty,
            shr,
            keep_fraction,
        })
    }

    /// Evaluate one substep: control, timers, curves, powers, the tank's
    /// conduction/injection/draw evolution, and the substep's zone/waste-heat
    /// bookkeeping. Mutates the tank, the dispatch flags, and the timers; the
    /// caller aggregates the returned outcome and commits once per outer step.
    fn step_substep(
        &mut self,
        env: &EnvironmentState,
        dt_sub: Duration,
        invariants: &StepInvariants,
    ) -> crate::Result<SubstepOutcome> {
        self.update_control_with_inlet(env, Some(invariants.inlet));

        // Update compressor on/off timers for min-on-time and min-off-time enforcement.
        if self.compressor_on {
            let elapsed = self.compressor_on_since_s.get_or_insert(0.0);
            *elapsed += dt_sub.as_secs_f64();
            self.compressor_off_since_s = None;
        } else {
            self.compressor_on_since_s = None;
            let off_elapsed = self.compressor_off_since_s.get_or_insert(0.0);
            *off_elapsed += dt_sub.as_secs_f64();
        }

        // COP and capacity are sensed at the condenser-weighted tank
        // temperature: the lower-tank water the condenser actually heats, not
        // the whole-tank average. A stratified post-draw tank therefore keeps
        // its cold-water COP gain.
        let condenser_temp_c = self.condenser_temp_c();
        // Use wet-bulb temperature for COP/capacity curves: HPWH performance depends
        // on available enthalpy in the ambient air, not dry-bulb temperature alone.
        let wet_bulb_c = invariants.wet_bulb_c;
        let cop_raw = self.evaluate_cop_raw(wet_bulb_c, condenser_temp_c);
        // AHRI 210/240-2023: clamp finite COP telemetry to [0.0, 8.0].
        // Infinite curve outputs lock the compressor out and report 0.0
        // rather than clamping +Inf to a healthy-looking 8.0; NaN is
        // preserved so the `hpwh_cop_finite` invariant check below rejects it.
        let cop = if cop_raw.is_infinite() {
            0.0
        } else {
            cop_raw.clamp(0.0, 8.0)
        };
        // NaN survives the clamp above, so a NaN curve output is a typed
        // invariant violation in every build. Checked before this substep's
        // tank or telemetry mutation.
        if !cop.is_finite() {
            return Err(HaresError::InvariantViolation {
                check_name: "hpwh_cop_finite".to_string(),
                value: cop,
                tolerance: 0.0,
            });
        }
        // Capacity multiplier modulates the rated delivered heat based on ambient
        // wet-bulb and tank temperature, matching EnergyPlus/OCHRE HPWH model.
        let cap_raw = self.active_capacity_at(wet_bulb_c, condenser_temp_c);
        // A non-finite capacity is no usable capacity. Keep the invalid curve
        // out of the finite-only telemetry channel as well as the power math.
        let cap_mult = if cap_raw.is_finite() {
            cap_raw.max(0.0)
        } else {
            0.0
        };
        // capacity_actual_w = rated compressor input * cap_mult (rated capacity delivered).
        // power_input_w = capacity_actual_w / cop_actual (electrical input required).
        let capacity_actual_w = self.compressor_power_w * cap_mult;
        // Defense-in-depth with the single shared operability predicate: the
        // compressor delivers heat and draws power only when it is on and both
        // curves are operable (`cop_raw >= MIN_OPERABLE_COP` and `cap_raw > 0`,
        // both finite), preventing singular division and phantom heat exchange.
        let compressor_active =
            self.compressor_on && curve_lockout_reason(cop_raw, cap_raw).is_none();
        // The moment's nominal component draws: the pre-scaling values the
        // scaled draws below evaluate through their own rows (the
        // compressor and fan/parasitic through the unit row, the backup
        // element through the impedance share). The premise aggregate
        // weights this unit by their sum and answers the assembled
        // response, the scaled sum over it.
        let compressor_nominal_w = if compressor_active {
            (capacity_actual_w / cop_raw) * invariants.hp_duty
        } else {
            0.0
        };
        let backup_nominal_w = if self.backup_on {
            self.backup_element_power_w * invariants.er_duty
        } else {
            0.0
        };
        let compressor_power_w = if compressor_active {
            (capacity_actual_w / cop_raw) * invariants.hp_duty * invariants.motor_multiplier
        } else {
            0.0
        };
        let backup_power_w = if self.backup_on {
            self.backup_element_power_w * invariants.er_duty * invariants.resistive_multiplier
        } else {
            0.0
        };
        let mut switchover_unserved_w = invariants.availability.unserved(compressor_power_w)
            + invariants.availability.unserved(backup_power_w);
        let compressor_power_w = invariants.availability.served(compressor_power_w);
        let backup_power_w = invariants.availability.served(backup_power_w);

        // OCHRE WaterHeater.py:660-664: delivered heat from HP and ER.
        // HP delivers capacity_actual_w * duty to tank; electrical draw is compressor_power_w.
        // Gated on `compressor_active` so a non-finite `cop_raw` cannot make
        // `0.0 * NaN` a NaN delivery.
        let delivered_hp_w = if compressor_active {
            compressor_power_w * cop_raw
        } else {
            0.0
        };
        let delivered_er_w = backup_power_w * self.backup_efficiency;
        let q_tank_delivered_w = delivered_hp_w + delivered_er_w;

        // The substep's heat injections, built in the equipment's persistent
        // scratch (cleared, refilled): the condenser's per-node shares are
        // known up front, so the buffer allocates once and the step's steady
        // state pays nothing. Each node's share multiplies the heat by its
        // init-normalized weight.
        fill_heat_injections(
            &mut self.heat_injections_scratch,
            &self.condenser_node_weights,
            q_tank_delivered_w,
            self.tank.n_nodes(),
        );

        // Pre-step density serves both flow conversions and validates the
        // draw-derived values before the tank solve.
        let rho_top_pre = water_density_kg_m3(self.tank.node_temps()[0]);
        let tempered_flow_m3_s = super::dhw_flow_m3_s(
            &self.descriptor.name,
            invariants.draw_flow_rate_kg_s,
            rho_top_pre,
        )?;
        let hot_flow_m3_s = super::dhw_flow_m3_s(
            &self.descriptor.name,
            invariants.appliance_draw_kg_s,
            rho_top_pre,
        )?;
        super::validate_storage_draw_volumes_l(
            &self.descriptor.name,
            invariants.total_draw_kg_s,
            rho_top_pre,
            dt_sub,
            &self.draw_tracker,
            env.civil_time().hour(),
        )?;
        let draw = self.tank.step_tempered(
            TemperedDrawInputs {
                ambient_temp_c: invariants.inlet.dry_bulb_c,
                tempered_flow_m3_s,
                hot_flow_m3_s,
                mains_temp_c: invariants.mains_temp_c,
            },
            &self.heat_injections_scratch,
            invariants.tmv,
            dt_sub,
        )?;

        // The observer's volume uses the post-step top-node density, as it did
        // before runtime multipliers; the pre-step call above validates it
        // against the observer density floor.
        let draw_volume_l = super::storage_observer_draw_volume_l(
            &self.descriptor.name,
            invariants.total_draw_kg_s,
            self.tank.node_temps()[0],
            dt_sub,
        )?;

        // OCHRE WaterHeater.py:662: fan runs when compressor is on; parasitic when off.
        // Grid outage (de-energized bus): the standby parasitic draw is also lost:
        // compressor/backup are already forced off at the root in `update_control`.
        let fan_parasitic_w = if !env.grid.bus_energized(self.electrical_bus_id()) {
            0.0
        } else if self.compressor_on {
            self.fan_power_w
        } else {
            self.parasitic_power_w
        };

        // OCHRE WaterHeater.py:671: total electric = compressor + ER + fan/parasitic.
        // The fan/parasitic draw evaluates the unit row at the ACTUAL bus
        // voltage (the whole-unit row; the draws above carry the same
        // response). The nominal component draw is the pre-scaling sum;
        // storing it lets the premise aggregate answer the assembled
        // response, the scaled sum over it.
        let nominal_component_w = compressor_nominal_w + backup_nominal_w + fan_parasitic_w;
        switchover_unserved_w += invariants
            .availability
            .unserved(fan_parasitic_w * invariants.motor_multiplier);
        let fan_parasitic_w = invariants.availability.served(fan_parasitic_w);
        let electric_power_w =
            compressor_power_w + backup_power_w + fan_parasitic_w * invariants.motor_multiplier;
        // Q from the already-computed (voltage-scaled) real power.
        // Blended pf 0.97 on the total draw: OCHRE lab values are
        // whole-unit; per-component PFs are a future refinement hook.
        let reactive_power_var = self.zip.reactive_var_cached(
            &self.zip_pf_cache,
            electric_power_w,
            invariants.bus_voltage_pu,
        );

        // OCHRE WaterHeater.py:666-674: zone heat gains decomposed by SHR and lost_heat_fraction.
        // hp_waste = power_hp - delivered_hp (negative: HP extracts heat from zone)
        // er_waste = power_er - delivered_er (zero for 100% efficient electric)
        let hp_waste_w = compressor_power_w - delivered_hp_w; // negative when COP > 1
        let er_waste_w = backup_power_w - delivered_er_w; // zero for ideal ER
        let sensible_gain_w =
            (hp_waste_w * invariants.shr + fan_parasitic_w + er_waste_w) * invariants.keep_fraction;
        let latent_gain_w = hp_waste_w * (1.0 - invariants.shr) * invariants.keep_fraction;

        // zone_heat_extraction_w records the total heat moved from zone to tank.
        let zone_heat_extraction_w = delivered_hp_w - compressor_power_w;

        // OCHRE WaterHeater.py:678-685: split sensible gain between zone air and interior wall.
        // The wall share is tracked separately so downstream envelope solvers can
        // preserve the physical distinction between zone air and jacket coupling.
        let sensible_to_zone_w = sensible_gain_w * (1.0 - self.wall_heat_fraction);
        let sensible_to_wall_w = sensible_gain_w * self.wall_heat_fraction;

        Ok(SubstepOutcome {
            electric_power_w,
            reactive_power_var,
            switchover_unserved_w,
            compressor_power_w,
            backup_power_w,
            nominal_component_w,
            delivered_hp_w,
            zone_heat_extraction_w,
            sensible_to_zone_w,
            sensible_to_wall_w,
            latent_gain_w,
            unmet_load_w: draw.unmet_load_w,
            applied_skin_loss_w: self.tank.applied_skin_loss_w(),
            draw_outlet_temp_c: draw.outlet_temp_c,
            draw_volume_l,
            cop,
            cap_mult,
        })
    }

    /// Commit one outer step's ports, telemetry, output, and end-of-step state
    /// from the aggregated outcome. `partitioned` selects the tank telemetry
    /// skin-loss writer: a partitioned step publishes its aggregated applied
    /// skin loss, a single step the tank's own post-mixing value.
    fn commit_step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
        outcome: &OuterOutcome,
        partitioned: bool,
    ) -> crate::Result<()> {
        if outcome.electric_power_w > 0.0 || outcome.reactive_power_var != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: outcome.electric_power_w,
                reactive_power_var: outcome.reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w: outcome.switchover_unserved_w,
            })?;
        }

        if let Some(zone) = self.descriptor.zone {
            if outcome.sensible_to_zone_w != 0.0 || outcome.latent_gain_w != 0.0 {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: outcome.sensible_to_zone_w,
                    radiant_gain_w: 0.0,
                    latent_gain_w: outcome.latent_gain_w,
                    // HPWH compressor waste heat and evaporator moisture removal
                    // are mechanical equipment effects, not passive internal gains.
                    // EnergyPlus Engineering Reference: the HP evaporator extracts
                    // sensible + latent heat from zone air: the same physics as a
                    // standalone dehumidifier. OCHRE WaterHeater.py folds this into
                    // internal_sens_gain but HARES separates it for per-category
                    // diagnostics (mechanical conditioning vs occupant/appliance heat).
                    category: ThermalCategory::HvacDehumidification,
                })?;
            }
            if outcome.sensible_to_wall_w != 0.0 {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: outcome.sensible_to_wall_w,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    // Compressor waste heat routed to interior wall face.
                    // Shares JacketLoss with tank skin conduction (below);
                    // the two are distinguishable in per-category diagnostics
                    // only by telemetry (skin_loss_w, wall_sensible_gain_w).
                    // A dedicated HvacWasteHeat variant would allow full
                    // separation of HP-cycle losses from tank losses.
                    category: ThermalCategory::JacketLoss,
                })?;
            }
        }

        if let Some(zone) = self.descriptor.zone
            && outcome.skin_loss_w.abs() > 1e-3
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: outcome.skin_loss_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::JacketLoss,
            })?;
        }

        if outcome.total_draw_kg_s > 0.0 {
            // TMV blending is handled inside step_tempered; the aggregated
            // supply temperature already reflects the delivered temperature
            // after mixing-valve adjustment.
            ports.accumulate(&PortContribution::Fluid {
                loop_id: self.loop_id,
                flow_rate_kg_s: outcome.total_draw_kg_s,
                supply_temp_c: outcome.supply_temp_c,
                return_temp_c: outcome.mains_temp_c,
                fluid_type: self.fluid_type,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;
        }

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.tank_avg_temp_c,
            tk::TANK_AVG_TEMP_C,
            weighted_average_tank_temp(self.tank.node_temps(), self.tank.node_volumes_m3()),
        );
        self.telemetry
            .set_existing_cached(&mut self.telemetry_caches.cop, tk::COP, outcome.cop);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cap_mult,
            tk::CAP_MULT,
            outcome.cap_mult,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            outcome.electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            outcome.reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.compressor_kw,
            tk::COMPRESSOR_KW,
            outcome.compressor_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.element_kw,
            tk::ELEMENT_KW,
            outcome.backup_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.compressor_power_w,
            tk::COMPRESSOR_POWER_W,
            outcome.compressor_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.backup_element_power_w,
            tk::BACKUP_ELEMENT_POWER_W,
            outcome.backup_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.zone_heat_extraction_w,
            tk::ZONE_HEAT_EXTRACTION_W,
            outcome.zone_heat_extraction_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.draw_flow_rate_kg_s,
            tk::DRAW_FLOW_RATE_KG_S,
            outcome.total_draw_kg_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.wall_sensible_gain_w,
            tk::WALL_SENSIBLE_GAIN_W,
            outcome.sensible_to_wall_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.unmet_load_w,
            tk::UNMET_LOAD_W,
            outcome.unmet_load_w,
        );
        let mode = aggregate_operating_mode(
            self.compressor_on,
            self.backup_on,
            outcome.compressor_power_w,
            outcome.backup_power_w,
            outcome.electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            operating_mode_telemetry_code(mode),
        );
        if partitioned {
            self.tank
                .update_node_telemetry_with_skin_loss(&mut self.telemetry, outcome.skin_loss_w);
        } else {
            self.tank.update_node_telemetry(&mut self.telemetry);
        }
        let core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(
                    (outcome.electric_power_w).max(0.0),
                )),
                reactive_power_var: Some(outcome.reactive_power_var),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(mode),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        // Reset transient ctrl_load_fraction after this step so it does not
        // carry over to the next step unless reapplied by the controller.
        self.ctrl_load_fraction = 1.0;
        // The base output fields commit only after the step's fallible port work.
        self.last_nominal_draw_w =
            (outcome.nominal_component_w > 0.0).then_some(outcome.nominal_component_w);
        self.core_output = core_output;

        self.draw_tracker.accumulate(
            &self.descriptor.name,
            outcome.draw_volume_l,
            env.civil_time().hour(),
        )?;

        // Advance the DR duration once per step, at the step's end: control
        // runs after dispatch and again in this unit's `step`, so a countdown
        // that lived there burned multiple timesteps of the event per step.
        // The step whose interval the event covers stays shed, and the release
        // lands on the next step's control pass.
        if let Some(remaining) = self.dr_duration_remaining_s {
            let next = remaining - dt.as_secs_f64();
            if next <= 0.0 {
                self.dr_duration_remaining_s = None;
                self.apply_dr_level(DRLevel::Normal);
            } else {
                self.dr_duration_remaining_s = Some(next);
            }
        }

        Ok(())
    }
}

impl HeatPumpWH {
    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        self.warnings.clear();
        let c = config.require_typed::<HeatPumpWaterHeaterConfig>("Heat Pump Water Heater")?;
        c.validate()?;

        // Preserve-when-absent: an absent `equipment_id` key keeps the
        // descriptor's existing (assembly-injected) identity instead of
        // clobbering it: `None` from the tri-state reader means "not
        // configured here", not "unassigned".
        if let Some(id) = equipment_id_from_config(config)? {
            self.descriptor.id = EquipmentId(id);
        }
        self.siting.resolve(config, c.zone_type.as_deref())?;
        self.descriptor.zone = self.siting.zone();
        self.descriptor.zone_type = c.zone_type.clone();
        // The loop id is stated input (its wiring's or the loop allocator's
        // assignment): an init without one cannot declare the supply loop,
        // and loop 0 is the unassigned sentinel, not a loop.
        self.loop_id = crate::hvac::helpers::require_loop_id(
            c.loop_id,
            "Heat Pump Water Heater",
            &config.name,
        )?;
        self.ports =
            siting::storage_ports(&[PortDeclaration::electrical()], &self.siting, self.loop_id);

        let tank_volume_m3 = c.tank_volume_m3.unwrap_or(DEFAULT_TANK_VOLUME_M3);
        let height_m = c.tank_height_m.unwrap_or(DEFAULT_TANK_HEIGHT_M).max(0.2);
        let diameter_m = (4.0 * tank_volume_m3 / (std::f64::consts::PI * height_m))
            .max(1e-6)
            .sqrt();
        let n_nodes = usize::from(c.tank_nodes.unwrap_or(6).max(1));
        self.thermostat_node = n_nodes.saturating_sub(1);
        self.thermostat_upper_node = 0;
        self.condenser_node = if n_nodes > 1 { n_nodes / 2 } else { 0 };
        (self.condenser_node_weights, self.heat_injections_scratch) = condenser_layout(n_nodes);

        self.setpoint_c = c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C);
        self.deadband_c = c.deadband_c.unwrap_or(DEFAULT_DEADBAND_C);
        self.configured_setpoint_c = self.setpoint_c;
        self.configured_deadband_c = self.deadband_c;

        let initial_tank_temp_c = c
            .initial_tank_temp_c
            .unwrap_or(self.setpoint_c - self.deadband_c / 10.0);

        let configured_ua_w_per_k = c.ua_w_per_k.unwrap_or(DEFAULT_UA_W_PER_K);
        self.configured_ua_w_per_k = configured_ua_w_per_k;
        self.configured_jacket_r_value_m2_k_w = c.jacket_r_value_m2_k_w;
        self.tank = StratifiedTank::new(StratifiedTankConfig {
            n_nodes,
            height_m,
            diameter_m,
            ua_w_per_k: super::apply_jacket_r_value(
                configured_ua_w_per_k,
                height_m,
                diameter_m,
                c.jacket_r_value_m2_k_w,
                super::FactorySkinInsulation::Standard,
            )?,
            conductivity_w_m_k: DEFAULT_CONDUCTIVITY_W_M_K,
            initial_temp_c: initial_tank_temp_c,
            element_nodes: [Some(self.condenser_node), Some(self.thermostat_node)],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })?;

        self.duty_cycle = 1.0;
        self.hp_duty_cycle = 1.0;
        self.er_duty_cycle = 1.0;
        self.mode_override = None;
        self.compressor_on = false;
        self.backup_on = false;

        // The rated COP is the config's COP times its performance adjustment.
        // An omitted compressor capacity is sized from it at the OCHRE nominal
        // electrical input, matching the dwelling autosizer; a default COP and
        // adjustment yield the 1725 W thermal default.
        let cop_rated =
            c.cop.unwrap_or(DEFAULT_RATED_COP) * c.performance_adjustment.unwrap_or(1.0);
        self.rated_cop = cop_rated;

        let compressor_power_w = c
            .compressor_power_w
            .unwrap_or(HPWH_COMPRESSOR_ELECTRICAL_INPUT_W * cop_rated);
        if !compressor_power_w.is_finite() || compressor_power_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "Heat Pump Water Heater: resolved compressor capacity {compressor_power_w} W \
                 must be positive and finite (500 W * effective rated COP {cop_rated})"
            )));
        }
        self.compressor_power_w = compressor_power_w;
        self.backup_element_power_w = c
            .backup_element_power_w
            .unwrap_or(DEFAULT_BACKUP_ELEMENT_POWER_W)
            .max(0.0);
        self.backup_enable_offset_c = c
            .backup_enable_offset_c
            .unwrap_or(DEFAULT_BACKUP_ENABLE_OFFSET_C);

        self.cop_curve_is_normalized = c.cop_curve_is_normalized.unwrap_or(false);

        self.cop_curve = BiquadraticCurve {
            coeffs: c.cop_biquadratic_coeffs.unwrap_or(DEFAULT_COP_CURVE),
            x1_bounds: DEFAULT_INLET_WET_BULB_BOUNDS_C,
            x2_bounds: DEFAULT_TANK_TEMP_BOUNDS_C,
            warn_on_clamp: false,
            output_min: None,
            output_max: None,
        };

        self.tempering_valve_setpoint_c = c.tempering_valve_setpoint_c.filter(|&t| t > 0.0);
        self.fixture_delivery_temp_c = c
            .fixture_delivery_temp_c
            .unwrap_or(super::DEFAULT_FIXTURE_DELIVERY_TEMP_C);
        self.capacity_curve = BiquadraticCurve {
            coeffs: c
                .capacity_biquadratic_coeffs
                .unwrap_or(DEFAULT_CAPACITY_CURVE),
            x1_bounds: self.cop_curve.x1_bounds,
            x2_bounds: self.cop_curve.x2_bounds,
            warn_on_clamp: false,
            output_min: Some(0.0),
            output_max: None,
        };

        // Low-power HPWH detection and coefficient branching.
        //
        // HARES divergence from OCHRE: OCHRE's HPXML import layer
        // (ochre/utils/hpxml.py:1174-1181) triggers low-power mode via an
        // exact-equality UEF == 4.9 sentinel: a "temporary flag for
        // designating 120V HPWHs in [the] panels branch of ResStock."
        // HARES generalizes to a continuous UEF-based compressor-class
        // transition: UEF >= 4.8 activates blending, UEF >= 4.9 identifies
        // the low-power compressor class, with a linear cross-fade of curve
        // outputs over [4.8, 5.0] to avoid a hard step discontinuity.
        // The low-power biquadratic coefficients themselves are verified
        // against OCHRE WaterHeater.py:469-470 and are a physically-distinct
        // compressor family independent of the triggering mechanism.
        // Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py:444, 462-474, 611-616.
        let effective_low_power = c
            .low_power_hpwh
            .unwrap_or_else(|| c.uniform_energy_factor.is_some_and(|uef| uef >= 4.9));

        // UEF cross-fade blend factor: linear interpolation in [4.8, 5.0].
        // Below 4.8 → standard curve; above 5.0 → pure low-power.
        // When low_power_hpwh is explicitly true without UEF, use pure low-power.
        // When UEF is in [4.8, 5.0) but below 4.9, effective_low_power is false
        // but blending still occurs for smooth COP/capacity continuity.
        // The cross-fade over UEF 4.8 to 5.0 is HARES's own choice, to avoid
        // a step change in COP and capacity at OCHRE's low-power threshold
        // of UEF 4.9 (vendors/OCHRE/ochre/Equipment/WaterHeater.py:444).
        let blend_factor = if c.cop_biquadratic_coeffs.is_none() {
            // Honour explicit low_power_hpwh override: when explicitly Some(false),
            // do not blend even if UEF would suggest it.
            // When low_power_hpwh is None, check UEF for auto-detection.
            let want_low_power = c
                .low_power_hpwh
                .unwrap_or_else(|| c.uniform_energy_factor.is_some_and(|uef| uef >= 4.8));
            if !want_low_power {
                0.0
            } else {
                c.uniform_energy_factor.map_or(1.0, |uef| {
                    if uef < 4.8 {
                        0.0
                    } else if uef < 5.0 {
                        (uef - 4.8) / 0.2
                    } else {
                        1.0
                    }
                })
            }
        } else {
            0.0
        };

        // Resolve the curve pair from the blend factor: a full replacement
        // swaps in the low-power pair, an intermediate factor keeps the
        // standard pair and records the cross-fade weight.
        self.low_power_cop_curve = None;
        self.low_power_capacity_curve = None;
        self.cop_curve_selection = if blend_factor > 0.0 {
            let lp_cop_curve = BiquadraticCurve {
                coeffs: DEFAULT_LOW_POWER_COP_CURVE,
                x1_bounds: self.cop_curve.x1_bounds,
                x2_bounds: self.cop_curve.x2_bounds,
                warn_on_clamp: false,
                output_min: None,
                output_max: None,
            };
            let lp_capacity_curve = BiquadraticCurve {
                coeffs: DEFAULT_LOW_POWER_CAPACITY_CURVE,
                x1_bounds: self.capacity_curve.x1_bounds,
                x2_bounds: self.capacity_curve.x2_bounds,
                warn_on_clamp: false,
                output_min: Some(0.0),
                output_max: None,
            };

            if (blend_factor - 1.0).abs() < 1e-9 {
                self.cop_curve = lp_cop_curve;
                self.capacity_curve = lp_capacity_curve;
                CopCurveSelection::LowPower
            } else {
                self.low_power_cop_curve = Some(lp_cop_curve);
                self.low_power_capacity_curve = Some(lp_capacity_curve);
                CopCurveSelection::Blended {
                    weight: blend_factor,
                }
            }
        } else {
            CopCurveSelection::Standard
        };

        // Resolve `cop_scale` once, after the final curve selection: the
        // default (`false`) multiplies the curve output directly by
        // `cop_rated`, while explicit `Some(true)` anchors the active curve
        // (including the low-power cross-fade) to `cop_rated` at the legacy
        // reference conditions. Capacity curves stay unnormalized.
        self.cop_scale = if self.cop_curve_is_normalized {
            let cop_at_ref = self
                .active_cop_at(LEGACY_COP_REF_WET_BULB_C, LEGACY_COP_REF_TANK_TEMP_C)
                .max(1e-6);
            (cop_rated / cop_at_ref).max(0.1)
        } else {
            cop_rated
        };

        let use_widened_bounds = effective_low_power || blend_factor > 0.0;

        self.min_ambient_temp_c = if use_widened_bounds {
            c.min_ambient_temp_c
                .unwrap_or(DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C)
        } else {
            c.min_ambient_temp_c.unwrap_or(DEFAULT_MIN_AMBIENT_TEMP_C)
        };
        self.max_ambient_temp_c = if use_widened_bounds {
            c.max_ambient_temp_c
                .unwrap_or(DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C)
        } else {
            c.max_ambient_temp_c.unwrap_or(DEFAULT_MAX_AMBIENT_TEMP_C)
        };
        self.max_tank_temp_c = c.max_tank_temp_c.unwrap_or(DEFAULT_MAX_TANK_TEMP_C);

        #[cfg(debug_assertions)]
        {
            if use_widened_bounds {
                debug_assert!(
                    (self.min_ambient_temp_c - DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C).abs() < 2e-3,
                    "low-power HPWH min_ambient_temp_c {} differs from expected {}",
                    self.min_ambient_temp_c,
                    DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C
                );
                debug_assert!(
                    (self.max_ambient_temp_c - DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C).abs() < 2e-3,
                    "low-power HPWH max_ambient_temp_c {} differs from expected {}",
                    self.max_ambient_temp_c,
                    DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C
                );
                match self.cop_curve_selection {
                    CopCurveSelection::Blended { .. } => {
                        debug_assert!(
                            self.low_power_cop_curve.is_some(),
                            "low_power_cop_curve must be set for a blended curve selection"
                        );
                        debug_assert!(
                            self.low_power_capacity_curve.is_some(),
                            "low_power_capacity_curve must be set for a blended curve selection"
                        );
                    }
                    CopCurveSelection::LowPower => {
                        debug_assert!(
                            self.cop_curve.coeffs != DEFAULT_COP_CURVE,
                            "COP curve must differ from standard when low-power is active"
                        );
                    }
                    CopCurveSelection::Standard => {}
                }
            }
        }

        self.shr = c.shr.unwrap_or(DEFAULT_SHR);
        self.lost_heat_fraction = c.lost_heat_fraction.unwrap_or(DEFAULT_LOST_HEAT_FRACTION);
        // OS-HPXML adds every HPWH gain to the zone air convectively
        // (waterheater.rb, apply_hpwh_zone_heat_gain_program: frac_radiant 0),
        // so with no explicit value nothing goes to a wall. OCHRE's
        // living-zone partition-wall split arrives as an explicit value from
        // the HPXML parse. A wall share needs a modeled zone's wall to land on.
        self.wall_heat_fraction = c.wall_heat_fraction.unwrap_or(0.0);
        if self.wall_heat_fraction != 0.0 && self.siting.zone().is_none() {
            return Err(HaresError::Equipment(format!(
                "{}: wall_heat_fraction {} needs a modeled zone, but the heater sits in a \
                 location with none",
                config.name, self.wall_heat_fraction
            )));
        }
        self.fan_power_w = c.fan_power_w.unwrap_or(DEFAULT_FAN_POWER_W);
        self.parasitic_power_w = c.parasitic_power_w.unwrap_or(DEFAULT_PARASITIC_POWER_W);
        self.backup_efficiency = c.backup_efficiency.unwrap_or(DEFAULT_BACKUP_EFFICIENCY);
        self.min_on_time_s = c.min_on_time_s.unwrap_or(DEFAULT_MIN_ON_TIME_S);
        self.min_off_time_s = c.min_off_time_s.unwrap_or(0.0);
        self.hp_only_mode = c.hp_only_mode.unwrap_or(false);

        self.element_hp_control =
            parse_element_hp_control_mode(c.element_hp_control_mode.as_deref())?;
        self.mains_temp_c = super::require_mains_temp_c(env, "Heat Pump Water Heater")?;
        self.draw_flow_rate_kg_s = c.draw_flow_rate_kg_s.unwrap_or(0.0);
        self.draw_flow_rate_source = c.draw_flow_rate_source.clone().map(|s| {
            s.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:draw_flow_rate_source", config.name),
            )
        });
        self.mains_temp_c_source = c.mains_temp_c_source.clone().map(|s| {
            s.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:mains_temp_c_source", config.name),
            )
        });
        self.appliance_draw_source = c.appliance_draw_flow_rate_source.clone().map(|s| {
            s.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:appliance_draw_flow_rate_source", config.name),
            )
        });
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);

        self.compressor_on_since_s = None;
        self.compressor_off_since_s = None;
        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.ctrl_load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.descriptor.telemetry_fields = telemetry_fields(n_nodes);
        self.telemetry = default_telemetry();
        self.tank.register_node_telemetry(&mut self.telemetry);
        self.core_output = CoreOutput::default();
        self.draw_tracker = super::DrawVolumeTracker::new();
        self.inlet_cache = None;
        self.curve_lockout_warned = false;

        #[cfg(feature = "observe")]
        {
            tracing::info!(
                equipment = %config.name,
                low_power_hpwh = effective_low_power,
                blend_factor = self.cop_curve_selection.blend_weight(),
                curve_set = self.cop_curve_selection.label(),
                min_ambient_c = self.min_ambient_temp_c,
                max_ambient_c = self.max_ambient_temp_c,
                cop_curve_is_normalized = self.cop_curve_is_normalized,
                cop_scale = self.cop_scale,
                "HPWH curve selection"
            );
        }

        Ok(())
    }
}

impl Equipment for HeatPumpWH {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            self.draw_flow_rate_source.as_ref(),
            self.mains_temp_c_source.as_ref(),
            self.appliance_draw_source.as_ref(),
        ])
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        let mut sources = [
            self.draw_flow_rate_source.as_mut(),
            self.mains_temp_c_source.as_mut(),
            self.appliance_draw_source.as_mut(),
        ];
        Ok(crate::schedule_helpers::remap_schedule_sources(
            &mut sources,
            remaps,
        ))
    }

    fn reset_stochastic_state(&mut self) {
        // The draw, mains and appliance sources at their seeds and
        // cursors: the production phase reads them from the construction
        // position, whatever the warm-up drew.
        if let Some(source) = self.draw_flow_rate_source.as_mut() {
            source.reset();
        }
        if let Some(source) = self.mains_temp_c_source.as_mut() {
            source.reset();
        }
        if let Some(source) = self.appliance_draw_source.as_mut() {
            source.reset();
        }
    }

    fn checkpoint_version() -> u32 {
        HPWH_CHECKPOINT_VERSION
    }

    fn usage_group(&self) -> Option<UsageGroup> {
        Some(UsageGroup::WaterHeaters)
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        let mut parameters = vec![
            hares_types::ResolvedParameter::new(
                "heating_capacity_w",
                self.compressor_power_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "setpoint_c",
                self.setpoint_c,
                hares_types::Unit::Celsius,
            ),
            hares_types::ResolvedParameter::new(
                "tank_volume_m3",
                self.tank.total_volume_m3(),
                hares_types::Unit::CubicMeter,
            ),
            hares_types::ResolvedParameter::new(
                "ua_w_k",
                self.tank.ua_w_per_k(),
                hares_types::Unit::WattPerKelvin,
            ),
            hares_types::ResolvedParameter::new(
                "ua_w_per_k",
                self.configured_ua_w_per_k,
                hares_types::Unit::WattPerKelvin,
            ),
            hares_types::ResolvedParameter::new(
                "rated_cop",
                self.rated_cop,
                hares_types::Unit::Dimensionless,
            ),
        ];
        if let Some(jacket) = self.configured_jacket_r_value_m2_k_w {
            parameters.push(hares_types::ResolvedParameter::new(
                "jacket_r_value_m2_k_w",
                jacket,
                hares_types::Unit::None,
            ));
        }
        parameters
    }

    fn water_heater_schedule_info(&self) -> Option<hares_types::WaterHeaterScheduleInfo> {
        Some(hares_types::WaterHeaterScheduleInfo {
            class: "Heat Pump Water Heater".to_string(),
            instance_name: self.descriptor.name.clone(),
            hot_supply_temp_c: self
                .tempering_valve_setpoint_c
                .unwrap_or(self.configured_setpoint_c),
            fraction_dhw_load_served: 1.0,
            system_id: None,
            appliance_draw_column_index: crate::schedule_helpers::schedule_source_column_index(
                self.appliance_draw_source.as_ref(),
            ),
        })
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ambient_location(&self) -> Option<hares_types::AmbientLocation> {
        self.siting.ambient_location()
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.init_typed(config, env)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    /// A heat pump water heater has no pre-solver preparation: control runs
    /// after actor dispatch and again in `step` with the resolved inlet. This
    /// explicit no-op keeps Step 1c from solving the evaporator wet-bulb or
    /// committing control before actor dispatch.
    fn prepare_control(&mut self, _env: &EnvironmentState) {}

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.update_control_with_inlet(env, None)
    }

    /// Advance the heat pump water heater one outer step.
    ///
    /// A `dt` of at most `MAX_HPWH_SUBSTEP_NS` runs the shared substep
    /// evaluation once and commits it through the single-substep outer
    /// outcome, so its result is bitwise identical to the pre-change
    /// single-step result; a coarser `dt` is partitioned into exact
    /// nanosecond-conserving substeps, each re-evaluating control and evolving
    /// the tank, with the outer powers the duration-weighted averages of the
    /// substeps.
    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        // Evaporator inlet: the zone's air, or the location's ambient air.
        // Take the active control pass's cache into a local so the timestep
        // reuses its solve, and the equipment field is empty on every exit
        // path (including an early `?`), never carrying across steps.
        let mut inlet_cache = self.inlet_cache.take();
        let inlet = self
            .siting
            .inlet_air_cached(env, &self.descriptor.name, &mut inlet_cache)?;
        // Every once-per-step input, including all three ScheduleSource reads,
        // resolves before any tank or timer mutation so each cursor advances
        // exactly once per outer step.
        let invariants = self.resolve_step_invariants(env, inlet)?;
        // Fail closed on non-finite conversions or draw volume before any
        // substep mutates the tank, timers, or ports.
        let rho_top_pre = water_density_kg_m3(self.tank.node_temps()[0]);
        super::dhw_flow_m3_s(
            &self.descriptor.name,
            invariants.draw_flow_rate_kg_s,
            rho_top_pre,
        )?;
        super::dhw_flow_m3_s(
            &self.descriptor.name,
            invariants.appliance_draw_kg_s,
            rho_top_pre,
        )?;
        super::validate_storage_draw_volumes_l(
            &self.descriptor.name,
            invariants.total_draw_kg_s,
            rho_top_pre,
            dt,
            &self.draw_tracker,
            env.civil_time().hour(),
        )?;

        let total_ns = dt.as_nanos();
        if total_ns <= MAX_HPWH_SUBSTEP_NS {
            let substep = self.step_substep(env, dt, &invariants)?;
            let outer = OuterOutcome::from_single(&substep, &invariants, self.tank.skin_loss_w());
            self.commit_step(env, dt, ports, &outer, false)?;
        } else {
            // Exact nanosecond partition: `n` substeps of `base_ns` plus one
            // extra nanosecond on the first `rem_ns`, summing to `total_ns`
            // exactly. `base_ns + 1` never exceeds the substep ceiling, so the
            // cast to the `Duration` constructor's `u64` is exact.
            let (n, base_ns, rem_ns) = partition_substeps(dt, &self.descriptor.name)?;
            let mut accumulator = SubstepAccumulator::default();
            for k in 0..n {
                let sub_ns = base_ns + u128::from((k as u128) < rem_ns);
                let dt_sub = Duration::from_nanos(sub_ns as u64);
                let substep = self.step_substep(env, dt_sub, &invariants)?;
                accumulator.add(&substep, dt_sub.as_secs_f64());
            }
            let outer = accumulator.finish(dt.as_secs_f64(), &invariants);
            self.commit_step(env, dt, ports, &outer, true)?;
        }

        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        Some(hares_types::ThermostatBandClass::Tank)
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn stored_energy_j(&self) -> Option<f64> {
        Some(self.tank.stored_energy_j())
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::continuity::capture_storage_continuity(
            &self.tank,
            self.draw_flow_rate_source.as_ref(),
            self.mains_temp_c_source.as_ref(),
            self.appliance_draw_source.as_ref(),
        ))
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        let name = self.descriptor.name.clone();
        let mean_tank_temp_c = super::continuity::apply_storage_continuity(
            &name,
            &mut self.tank,
            self.max_tank_temp_c,
            state,
            super::continuity::StorageScheduleSources {
                draw: &mut self.draw_flow_rate_source,
                mains: &mut self.mains_temp_c_source,
                appliance: &mut self.appliance_draw_source,
            },
            &mut self.warnings,
        )?;
        self.setpoint_c = self.configured_setpoint_c;
        self.deadband_c = self.configured_deadband_c;
        self.duty_cycle = 1.0;
        self.hp_duty_cycle = 1.0;
        self.er_duty_cycle = 1.0;
        self.mode_override = None;
        self.compressor_on = false;
        self.backup_on = false;
        self.compressor_on_since_s = None;
        self.compressor_off_since_s = None;
        self.last_nominal_draw_w = None;
        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.ctrl_load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.draw_tracker = super::DrawVolumeTracker::new();
        self.inlet_cache = None;
        self.curve_lockout_warned = false;
        self.telemetry = default_telemetry();
        self.tank.register_node_telemetry(&mut self.telemetry);
        self.telemetry.insert(tk::TANK_AVG_TEMP_C, mean_tank_temp_c);
        self.telemetry_caches = HeatPumpWhTelemetryCaches::default();
        self.core_output = CoreOutput::default();
        Ok(())
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &HpwhState {
                setpoint_c: self.setpoint_c,
                deadband_c: self.deadband_c,
                compressor_on: self.compressor_on,
                backup_on: self.backup_on,
                duty_cycle: self.duty_cycle,
                hp_duty_cycle: self.hp_duty_cycle,
                er_duty_cycle: self.er_duty_cycle,
                mode_override: self.mode_override,
                element_hp_control: self.element_hp_control,
                tank_state: self.tank.save_state()?,
                tank_avg_temp_c: self.telemetry.get(tk::TANK_AVG_TEMP_C).unwrap_or(0.0),
                cop: self.telemetry.get(tk::COP).unwrap_or(0.0),
                cap_mult: self.telemetry.get(tk::CAP_MULT).unwrap_or(1.0),
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                last_nominal_draw_w: self.last_nominal_draw_w,
                reactive_power_var: self.telemetry.get(tk::REACTIVE_POWER_KVAR).unwrap_or(0.0),
                compressor_power_w: self.telemetry.get(tk::COMPRESSOR_POWER_W).unwrap_or(0.0),
                backup_element_power_w: self
                    .telemetry
                    .get(tk::BACKUP_ELEMENT_POWER_W)
                    .unwrap_or(0.0),
                zone_heat_extraction_w: self
                    .telemetry
                    .get(tk::ZONE_HEAT_EXTRACTION_W)
                    .unwrap_or(0.0),
                wall_sensible_gain_w: self.telemetry.get(tk::WALL_SENSIBLE_GAIN_W).unwrap_or(0.0),
                unmet_load_w: self.telemetry.get(tk::UNMET_LOAD_W).unwrap_or(0.0),
                draw_flow_rate_kg_s: self.telemetry.get(tk::DRAW_FLOW_RATE_KG_S).unwrap_or(0.0),
                compressor_on_since_s: self.compressor_on_since_s,
                compressor_off_since_s: self.compressor_off_since_s,
                min_on_time_s: self.min_on_time_s,
                min_off_time_s: self.min_off_time_s,
                dr_level: self.dr_level,
                dr_setpoint_offset_c: self.dr_setpoint_offset_c,
                dr_load_fraction: self.dr_load_fraction,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                draw_source_state: self
                    .draw_flow_rate_source
                    .as_ref()
                    .map(capture_schedule_source_state),
                mains_source_state: self
                    .mains_temp_c_source
                    .as_ref()
                    .map(capture_schedule_source_state),
                appliance_draw_source_state: self
                    .appliance_draw_source
                    .as_ref()
                    .map(capture_schedule_source_state),
                runtime_usage_multiplier: self.runtime_usage_multiplier,
            },
            Self::checkpoint_version(),
            "HeatPumpWH",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::None,
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "HeatPumpWH", self.descriptor().id, |snap| {
            snap.extra_none("HeatPumpWH", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: HpwhState = load_versioned(
            state,
            Self::checkpoint_version(),
            "HeatPumpWH",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier = super::restore_runtime_usage_multiplier(
            "HeatPumpWH",
            decoded.runtime_usage_multiplier,
        )?;
        self.setpoint_c = decoded.setpoint_c;
        self.deadband_c = restored_tank_deadband_c(decoded.deadband_c)?;
        self.compressor_on = decoded.compressor_on;
        self.backup_on = decoded.backup_on;
        self.duty_cycle = decoded.duty_cycle;
        self.hp_duty_cycle = decoded.hp_duty_cycle;
        self.er_duty_cycle = decoded.er_duty_cycle;
        self.mode_override = decoded.mode_override;
        self.element_hp_control = decoded.element_hp_control;
        self.compressor_on_since_s = decoded.compressor_on_since_s;
        self.compressor_off_since_s = decoded.compressor_off_since_s;
        self.min_on_time_s = decoded.min_on_time_s;
        self.min_off_time_s = decoded.min_off_time_s;
        self.dr_level = decoded.dr_level;
        self.dr_setpoint_offset_c = decoded.dr_setpoint_offset_c;
        self.dr_load_fraction = decoded.dr_load_fraction;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        // The moment's assembled base restores with the draw it un-scales;
        // a non-finite or non-positive report is no base.
        self.last_nominal_draw_w = decoded
            .last_nominal_draw_w
            .filter(|nominal_w| nominal_w.is_finite() && *nominal_w > 0.0);
        restore_optional_source(&mut self.draw_flow_rate_source, decoded.draw_source_state)?;
        restore_optional_source(&mut self.mains_temp_c_source, decoded.mains_source_state)?;
        restore_optional_source(
            &mut self.appliance_draw_source,
            decoded.appliance_draw_source_state,
        )?;
        self.runtime_usage_multiplier = runtime_usage_multiplier;
        self.ctrl_load_fraction = 1.0;
        self.tank.load_state(&decoded.tank_state)?;

        self.telemetry
            .insert(tk::TANK_AVG_TEMP_C, decoded.tank_avg_temp_c);
        self.telemetry.insert(tk::COP, decoded.cop);
        self.telemetry.insert(tk::CAP_MULT, decoded.cap_mult);
        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry
            .insert(tk::REACTIVE_POWER_KVAR, decoded.reactive_power_var);
        self.telemetry
            .insert(tk::COMPRESSOR_KW, decoded.compressor_power_w);
        self.telemetry
            .insert(tk::ELEMENT_KW, decoded.backup_element_power_w);
        self.telemetry
            .insert(tk::COMPRESSOR_POWER_W, decoded.compressor_power_w);
        self.telemetry
            .insert(tk::BACKUP_ELEMENT_POWER_W, decoded.backup_element_power_w);
        self.telemetry
            .insert(tk::ZONE_HEAT_EXTRACTION_W, decoded.zone_heat_extraction_w);
        self.telemetry
            .insert(tk::WALL_SENSIBLE_GAIN_W, decoded.wall_sensible_gain_w);
        self.telemetry
            .insert(tk::UNMET_LOAD_W, decoded.unmet_load_w);
        self.telemetry
            .insert(tk::DRAW_FLOW_RATE_KG_S, decoded.draw_flow_rate_kg_s);
        // One unified restorable mode for both faces of the restore: the
        // persisted `(compressor_on, backup_on)` dispatch widened by the
        // checkpointed component draws, resolved against the persisted flow.
        // `step` calls the same helper, so a restored unit reports the mode
        // the checkpoint's moment actually delivered.
        let restored_mode = aggregate_operating_mode(
            decoded.compressor_on,
            decoded.backup_on,
            decoded.compressor_power_w,
            decoded.backup_element_power_w,
            decoded.electric_w,
        );
        self.telemetry.insert(
            tk::OPERATING_MODE,
            operating_mode_telemetry_code(restored_mode),
        );
        // Rebuild the restore-instant output from the persisted step
        // values. The flows are the checkpointed
        // `electric_w`/`reactive_power_var`. `CoreOutput::default()` (all
        // fields `None`) violates the capability-presence rules for every
        // declared capability (ELECTRIC/REACTIVE/HAS_MODE): the restore
        // contract is that a checkpoint restores a state
        // `validate_core_contract` accepts.
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(decoded.electric_w.max(0.0))),
                reactive_power_var: Some(decoded.reactive_power_var),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(restored_mode),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        // A restored unit starts a fresh timestep and warning lifecycle:
        // neither the pre-restore inlet cache nor the one-shot curve-lockout
        // warning latch survives restore, matching a fresh-process restore.
        self.inlet_cache = None;
        self.curve_lockout_warned = false;

        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                let update =
                    tank_thermostat_update(*heating_setpoint_c, *cooling_setpoint_c, *deadband_c)?;
                if update.changes_setpoint() {
                    self.setpoint_c =
                        update.setpoint_c(self.setpoint_c, self.configured_setpoint_c);
                }
                self.deadband_c = update.deadband_c(self.deadband_c, self.configured_deadband_c);
            }
            ControlSignal::DutyCycle {
                on_fraction,
                component,
                ..
            } => {
                if !on_fraction.is_finite() || !(0.0..=1.0).contains(on_fraction) {
                    return Err(HaresError::Control(format!(
                        "invalid duty cycle for HeatPumpWH: {on_fraction}"
                    )));
                }
                match component {
                    Some(DutyCycleComponent::Compressor) => {
                        self.hp_duty_cycle = *on_fraction;
                    }
                    Some(DutyCycleComponent::BackupElement) => {
                        self.er_duty_cycle = *on_fraction;
                    }
                    None => {
                        self.duty_cycle = *on_fraction;
                    }
                }
            }
            ControlSignal::ModeOverride { mode } => {
                self.mode_override = Some(*mode);
            }
            ControlSignal::ModeOverrideRelease => {
                self.mode_override = None;
            }
            ControlSignal::LoadFraction { fraction } => {
                self.ctrl_load_fraction = fraction.clamp(0.0, 1.0);
            }
            ControlSignal::UsageMultiplier { multiplier } => {
                self.runtime_usage_multiplier = validate_usage_multiplier(*multiplier)?;
            }
            ControlSignal::PowerLimit { max_power_w, .. } => {
                let rated_w = self.compressor_power_w + self.backup_element_power_w;
                if rated_w > 0.0 {
                    let max_fraction = ((max_power_w) / rated_w).clamp(0.0, 1.0);
                    self.ctrl_load_fraction = self.ctrl_load_fraction.min(max_fraction);
                }
            }
            ControlSignal::DemandResponse { level, duration_s } => {
                let (level, duration_s) = demand_response_command(*level, *duration_s);
                self.apply_dr_level(level);
                self.dr_duration_remaining_s = duration_s;
            }
            _ => {}
        }
        Ok(())
    }

    fn provenance_lines(&self) -> Vec<String> {
        vec![
            format!(
                "# eq cop_curve_is_normalized: {} -> {}",
                self.descriptor.name, self.cop_curve_is_normalized
            ),
            format!(
                "# eq cop_scale: {} -> {:.4}",
                self.descriptor.name, self.cop_scale
            ),
        ]
    }
}

impl HeatPumpWH {
    fn apply_dr_level(&mut self, level: DRLevel) {
        self.dr_level = level;
        match level {
            DRLevel::Normal => {
                self.dr_setpoint_offset_c = 0.0;
                self.dr_load_fraction = 1.0;
            }
            DRLevel::Moderate => {
                self.dr_setpoint_offset_c = -3.0;
                self.dr_load_fraction = 1.0;
            }
            DRLevel::High => {
                self.dr_setpoint_offset_c = -6.0;
                self.dr_load_fraction = 0.8;
            }
            DRLevel::Critical => {
                self.dr_setpoint_offset_c = -10.0;
                self.dr_load_fraction = 0.5;
            }
            DRLevel::GridEmergency => {
                self.dr_setpoint_offset_c = 0.0;
                self.dr_load_fraction = 0.0;
            }
        }
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Heat Pump Water Heater",
        Box::new(|config| Box::new(HeatPumpWH::new(config))),
    );
    registry.register("HPWH", Box::new(|config| Box::new(HeatPumpWH::new(config))));
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(12);
    telemetry.insert(tk::TANK_AVG_TEMP_C, 0.0);
    telemetry.insert(tk::COP, 0.0);
    telemetry.insert(tk::CAP_MULT, 1.0);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::COMPRESSOR_KW, 0.0);
    telemetry.insert(tk::ELEMENT_KW, 0.0);
    telemetry.insert(tk::COMPRESSOR_POWER_W, 0.0);
    telemetry.insert(tk::BACKUP_ELEMENT_POWER_W, 0.0);
    telemetry.insert(tk::ZONE_HEAT_EXTRACTION_W, 0.0);
    telemetry.insert(tk::DRAW_FLOW_RATE_KG_S, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::WALL_SENSIBLE_GAIN_W, 0.0);
    telemetry.insert(tk::UNMET_LOAD_W, 0.0);
    telemetry
}

fn telemetry_fields(n_nodes: usize) -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::temp_c(
            tk::TANK_AVG_TEMP_C,
            "Volume-weighted average tank temperature",
        ),
        TelemetryField::ratio(tk::COP, "Instantaneous heat-pump COP"),
        TelemetryField::ratio(
            tk::CAP_MULT,
            "Capacity curve multiplier (function of wet-bulb and tank temperature)",
        ),
        TelemetryField::power_kw(
            tk::ELECTRIC_KW,
            "Total electrical power draw (compressor + backup + fan + parasitic)",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging), blended pf on total draw",
        ),
        TelemetryField::power_kw(tk::COMPRESSOR_KW, "Heat pump compressor electric power"),
        TelemetryField::power_kw(tk::ELEMENT_KW, "Backup resistance element electric power"),
        TelemetryField::power_w(tk::COMPRESSOR_POWER_W, "Compressor electric power"),
        TelemetryField::power_w(
            tk::BACKUP_ELEMENT_POWER_W,
            "Backup resistance element power",
        ),
        TelemetryField::power_w(
            tk::ZONE_HEAT_EXTRACTION_W,
            "Heat extracted from surrounding zone air",
        ),
        TelemetryField::flow_mean(
            tk::DRAW_FLOW_RATE_KG_S,
            hares_types::Unit::KilogramPerSecond,
            "Domestic hot water draw flow rate",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "0=Off, 1=HP, 2=Backup, 3=HP+Backup",
        ),
        TelemetryField::power_w(
            tk::WALL_SENSIBLE_GAIN_W,
            "Sensible heat directed to interior wall surfaces (wall_heat_fraction share)",
        ),
        TelemetryField::power_w(
            tk::UNMET_LOAD_W,
            "Unmet fixture load: heat not delivered because outlet temp < fixture setpoint",
        ),
    ];
    for i in 0..n_nodes {
        fields.push(TelemetryField::temp_c_owned(
            tk::tank_node_key(i),
            format!("Tank node {i} temperature"),
        ));
    }
    fields.push(TelemetryField::power_w(
        tk::SKIN_LOSS_W,
        "Tank jacket (skin) heat loss to the surrounding zone or ambient location",
    ));
    fields
}

/// The condenser layout for an `n_nodes` tank: the normalized distribution
/// weights and a scratch buffer sized to the injection bound (at most one
/// entry per tank node).
fn condenser_layout(n_nodes: usize) -> (Vec<f64>, Vec<(usize, f64)>) {
    let mut weights = default_condenser_weights(n_nodes);
    let sum: f64 = weights.iter().sum();
    if sum > 0.0 {
        for weight in &mut weights {
            *weight /= sum;
        }
    }
    (weights, Vec::with_capacity(n_nodes))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        EnvironmentState, GridState, PortSlots, ThermalAccumulator, WeatherState, ZoneId,
        ZoneState, telemetry_keys as tk,
    };

    use super::{CopCurveSelection, HeatPumpWH, condenser_layout, weighted_average_tank_temp};
    use crate::water_heater::hpwh_compressor::{
        DEFAULT_CAPACITY_CURVE, DEFAULT_COP_CURVE, DEFAULT_INLET_WET_BULB_BOUNDS_C,
        DEFAULT_LOW_POWER_CAPACITY_CURVE, DEFAULT_LOW_POWER_COP_CURVE,
        DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C, DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C,
        DEFAULT_MIN_AMBIENT_TEMP_C, DEFAULT_RATED_COP, DEFAULT_TANK_TEMP_BOUNDS_C,
        LEGACY_COP_REF_TANK_TEMP_C, LEGACY_COP_REF_WET_BULB_C, MIN_OPERABLE_COP,
        OCHRE_12NODE_CONDENSER_WEIGHTS, condenser_weighted_tank_temp, default_condenser_weights,
        fill_heat_injections,
    };
    use crate::{Equipment, EquipmentConfig, EquipmentTypedConfig, HeatPumpWaterHeaterConfig};

    fn env(zone_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                ..Default::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    pub(super) fn base_typed_config() -> HeatPumpWaterHeaterConfig {
        HeatPumpWaterHeaterConfig {
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            cop: Some(2.5),
            backup_element_power_w: Some(4500.0),
            ua_w_per_k: None,
            setpoint_c: Some(52.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(40.0),
            tank_nodes: None,
            tempering_valve_setpoint_c: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            appliance_draw_flow_rate_source: None,
            compressor_power_w: Some(1200.0),
            backup_enable_offset_c: Some(13.0),
            min_ambient_temp_c: None,
            max_ambient_temp_c: None,
            min_on_time_s: Some(0.0),
            min_off_time_s: Some(0.0),
            hp_only_mode: Some(false),
            element_hp_control_mode: None,
            fan_power_w: Some(35.0),
            parasitic_power_w: Some(1.0),
            backup_efficiency: Some(1.0),
            shr: Some(0.88),
            lost_heat_fraction: Some(0.0),
            wall_heat_fraction: Some(0.0),
            capacity_biquadratic_coeffs: None,
            cop_biquadratic_coeffs: None,
            cop_curve_is_normalized: None,
            performance_adjustment: Some(1.0),
            zone_type: Some("conditioned".to_string()),
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            fixture_delivery_temp_c: None,
            low_power_hpwh: None,
            uniform_energy_factor: None,
        }
    }

    pub(super) fn equipment_config(typed: HeatPumpWaterHeaterConfig) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "HPWH".to_string(),
            HeatPumpWaterHeaterConfig::equipment_type_name().to_string(),
            typed,
        )
        .unwrap()
    }

    pub(super) fn config() -> EquipmentConfig {
        equipment_config(base_typed_config())
    }

    #[cfg(feature = "observe")]
    #[derive(Clone, Default)]
    struct CurveLogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    #[cfg(feature = "observe")]
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CurveLogBuffer {
        type Writer = CurveLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            CurveLogWriter(std::sync::Arc::clone(&self.0))
        }
    }

    #[cfg(feature = "observe")]
    struct CurveLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    #[cfg(feature = "observe")]
    impl std::io::Write for CurveLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("curve log buffer mutex")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(feature = "observe")]
    fn capture_curve_selection_init(typed: HeatPumpWaterHeaterConfig) -> String {
        let buffer = CurveLogBuffer::default();
        let subscriber = tracing_subscriber::fmt::Subscriber::builder()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        let cfg = equipment_config(typed);
        tracing::subscriber::with_default(subscriber, || {
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &env(20.0)).expect("init should succeed");
        });
        let captured = buffer.0.lock().expect("curve log buffer mutex").clone();
        String::from_utf8(captured).expect("curve selection log is UTF-8")
    }

    /// A typed config stripped of its loop id fails init naming the
    /// equipment: the loop id is stated input (its wiring's or the loop
    /// allocator's assignment), loop 0 is the unassigned sentinel and not a
    /// loop, and no stand-in loop is stepped on. The pre-fix code accepted
    /// the absent id silently (`unwrap_or_default()`).
    #[test]
    fn init_without_a_loop_id_fails_naming_the_equipment() {
        let mut cfg = base_typed_config();
        cfg.loop_id = None;
        let config = crate::config::EquipmentConfig::from_typed(
            "HPWH".to_string(),
            "Heat Pump Water Heater".to_string(),
            cfg,
        )
        .expect("the loop-less config builds");
        let mut eq = HeatPumpWH::new(config.clone());
        let err = eq
            .init(&config, &env(21.0))
            .expect_err("a config with no loop id must fail init");
        let shown = err.to_string();
        assert!(
            shown.contains("Heat Pump Water Heater") && shown.contains("no fluid loop id"),
            "the error names the equipment and the missing loop id: {shown}"
        );
    }

    #[test]
    fn thermal_setpoint_band_follows_the_shared_contract() {
        let mut eq = HeatPumpWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();
        super::super::assert_tank_thermostat_contract(
            &mut eq,
            |e| (e.setpoint_c, e.deadband_c),
            |e, db| e.deadband_c = db,
        );
    }

    /// A heat pump water heater has no setpoint ramp: a setpoint override
    /// and its release both take effect at once and hold across control
    /// updates.
    #[test]
    fn a_release_restores_the_configured_setpoint_at_once() {
        use hares_types::ControlSignal;
        let mut eq = HeatPumpWH::new(config());
        let env = env(21.0);
        eq.init(&config(), &env).unwrap();
        let configured = eq.setpoint_c;
        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(configured + 5.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        assert_eq!(eq.setpoint_c, configured + 5.0);
        eq.update_control(&env);
        assert_eq!(eq.setpoint_c, configured + 5.0);

        eq.apply_signal(&ControlSignal::thermal_release()).unwrap();
        assert_eq!(eq.setpoint_c, configured);
        eq.update_control(&env);
        assert_eq!(eq.setpoint_c, configured);
    }

    #[test]
    fn init_errors_on_unknown_element_hp_control_mode() {
        // A typo must not silently become MutuallyExclusive: the mode decides
        // whether backup elements can run alongside the compressor.
        let mut typed = base_typed_config();
        typed.element_hp_control_mode = Some("Simultaneus".to_string());
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(21.0))
            .expect_err("unknown element_hp_control_mode must fail init");
        assert!(
            format!("{err:?}").contains("element_hp_control_mode"),
            "error must name the offending key, got {err:?}"
        );
    }

    #[test]
    fn accepted_element_hp_control_mode_spellings_parse() {
        use super::ElementHpControlMode;

        for (mode, expected) in [
            ("Simultaneous", ElementHpControlMode::Simultaneous),
            ("simultaneous", ElementHpControlMode::Simultaneous),
            ("MutuallyExclusive", ElementHpControlMode::MutuallyExclusive),
            (
                "mutually exclusive",
                ElementHpControlMode::MutuallyExclusive,
            ),
        ] {
            let mut typed = base_typed_config();
            typed.element_hp_control_mode = Some(mode.to_string());
            let cfg = equipment_config(typed);
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &env(21.0)).unwrap();
            assert_eq!(eq.element_hp_control, expected, "spelling '{mode}'");
        }
    }

    /// An explicit backup element capacity survives init unchanged; the field
    /// is not derived from any other capacity.
    #[test]
    fn typed_init_preserves_explicit_backup_element_power() {
        let typed = HeatPumpWaterHeaterConfig {
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            cop: Some(2.5),
            backup_element_power_w: Some(4500.0),
            ua_w_per_k: None,
            setpoint_c: Some(52.0),
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            tempering_valve_setpoint_c: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: None,
            appliance_draw_flow_rate_source: None,
            compressor_power_w: None,
            backup_enable_offset_c: None,
            min_ambient_temp_c: None,
            max_ambient_temp_c: None,
            min_on_time_s: None,
            min_off_time_s: None,
            hp_only_mode: None,
            element_hp_control_mode: None,
            fan_power_w: None,
            parasitic_power_w: None,
            backup_efficiency: None,
            shr: None,
            lost_heat_fraction: None,
            wall_heat_fraction: None,
            capacity_biquadratic_coeffs: None,
            cop_biquadratic_coeffs: None,
            cop_curve_is_normalized: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            fixture_delivery_temp_c: None,
            low_power_hpwh: None,
            uniform_energy_factor: None,
        };
        let config = equipment_config(typed);
        let env = env(20.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &env).expect("typed init should succeed");

        assert_eq!(eq.backup_element_power_w, 4500.0);
    }

    #[test]
    fn typed_init_defaults_initial_tank_temp_close_to_top_of_deadband() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = None;
        let config = equipment_config(typed.clone());
        let env = env(20.0);

        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &env).expect("typed init should succeed");

        let expected = typed.setpoint_c.expect("base typed config has setpoint")
            - typed.deadband_c.expect("base typed config has deadband") / 10.0;
        let actual = weighted_average_tank_temp(eq.tank.node_temps(), eq.tank.node_volumes_m3());

        assert!(
            (actual - expected).abs() < 1e-9,
            "unspecified initial_tank_temp_c must default near the top of the deadband: expected {expected}, got {actual}"
        );
    }

    #[test]
    fn typed_init_honors_explicit_initial_tank_temp_override() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(41.25);
        let config = equipment_config(typed.clone());
        let env = env(20.0);

        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &env).expect("typed init should succeed");

        let actual = weighted_average_tank_temp(eq.tank.node_temps(), eq.tank.node_volumes_m3());
        assert!(
            (actual - 41.25).abs() < 1e-9,
            "explicit initial_tank_temp_c must be preserved"
        );
    }

    #[test]
    fn hpwh_default_thermal_capacity_matches_ochre() {
        let typed = HeatPumpWaterHeaterConfig {
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            cop: None,
            backup_element_power_w: None,
            ua_w_per_k: None,
            setpoint_c: None,
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            tempering_valve_setpoint_c: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: None,
            appliance_draw_flow_rate_source: None,
            compressor_power_w: None,
            backup_enable_offset_c: None,
            min_ambient_temp_c: None,
            max_ambient_temp_c: None,
            min_on_time_s: None,
            min_off_time_s: None,
            hp_only_mode: None,
            element_hp_control_mode: None,
            fan_power_w: None,
            parasitic_power_w: None,
            backup_efficiency: None,
            shr: None,
            lost_heat_fraction: None,
            wall_heat_fraction: None,
            capacity_biquadratic_coeffs: None,
            cop_biquadratic_coeffs: None,
            cop_curve_is_normalized: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            fixture_delivery_temp_c: None,
            low_power_hpwh: None,
            uniform_energy_factor: None,
        };
        let config = equipment_config(typed);
        let e = env(20.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &e).expect("init should succeed");
        assert!(
            (eq.compressor_power_w - 1_725.0).abs() < 1e-9,
            "default thermal capacity must be 500 W × 3.45 COP = 1725 W; got {}",
            eq.compressor_power_w
        );
    }

    /// An omitted compressor capacity scales from the effective rated COP at
    /// the OCHRE nominal electrical input, not a fixed 1725 W thermal, and an
    /// explicit backup element value survives.
    #[test]
    fn typed_init_scales_an_omitted_compressor_from_the_rated_cop() {
        let mut typed = base_typed_config();
        typed.compressor_power_w = None;
        typed.cop = Some(2.5);
        typed.performance_adjustment = Some(0.8);
        typed.backup_element_power_w = Some(0.0);
        let cfg = equipment_config(typed);
        let e = env(20.0);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        assert!(
            (eq.compressor_power_w - 1_000.0).abs() < 1e-9,
            "500 W * 2.5 COP * 0.8 adjustment = 1000 W thermal, got {}",
            eq.compressor_power_w
        );
        assert_eq!(
            eq.backup_element_power_w, 0.0,
            "an explicit 0.0 backup element must survive init"
        );
    }

    /// A zero performance adjustment cannot size an omitted compressor to
    /// zero watts: direct construction fails closed just as autosizing and
    /// explicit compressor validation do.
    #[test]
    fn typed_init_rejects_a_zero_sized_compressor() {
        let mut typed = base_typed_config();
        typed.compressor_power_w = None;
        typed.cop = Some(2.5);
        typed.performance_adjustment = Some(0.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(20.0))
            .expect_err("a zero effective COP must not produce a zero-capacity compressor");
        assert!(
            err.to_string().contains("compressor capacity"),
            "the error must name the invalid resolved capacity, got {err}"
        );
    }

    #[test]
    fn low_power_hpwh_thermal_capacity_is_1499_4() {
        let typed = HeatPumpWaterHeaterConfig {
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            cop: None,
            backup_element_power_w: None,
            ua_w_per_k: None,
            setpoint_c: None,
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            tempering_valve_setpoint_c: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: None,
            appliance_draw_flow_rate_source: None,
            compressor_power_w: Some(1_499.4),
            backup_enable_offset_c: None,
            min_ambient_temp_c: None,
            max_ambient_temp_c: None,
            min_on_time_s: None,
            min_off_time_s: None,
            hp_only_mode: Some(true),
            element_hp_control_mode: None,
            fan_power_w: None,
            parasitic_power_w: None,
            backup_efficiency: None,
            shr: None,
            lost_heat_fraction: None,
            wall_heat_fraction: None,
            capacity_biquadratic_coeffs: None,
            cop_biquadratic_coeffs: None,
            cop_curve_is_normalized: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            fixture_delivery_temp_c: None,
            low_power_hpwh: Some(true),
            uniform_energy_factor: Some(5.0),
        };
        let config = equipment_config(typed);
        let e = env(20.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &e).expect("init should succeed");
        assert!(
            (eq.compressor_power_w - 1_499.4).abs() < 1e-9,
            "low-power HPWH thermal capacity must be 1499.4 W; got {}",
            eq.compressor_power_w
        );
        // UEF = 5.0 → blend_factor = 1.0 → capacity curve replaced with low-power set.
        assert!(
            eq.capacity_curve.coeffs == DEFAULT_LOW_POWER_CAPACITY_CURVE,
            "low-power HPWH must use low-power capacity curve; got {:?}",
            eq.capacity_curve.coeffs
        );
        assert!(
            eq.cop_curve.coeffs != DEFAULT_COP_CURVE,
            "low-power HPWH COP curve must differ from standard"
        );
        // Ambient bounds must be the widened low-power range.
        assert!(
            (eq.min_ambient_temp_c - DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C).abs() < 1e-3,
            "low-power HPWH must use widened min ambient {}; got {}",
            DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C,
            eq.min_ambient_temp_c
        );
        assert!(
            (eq.max_ambient_temp_c - DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C).abs() < 1e-3,
            "low-power HPWH must use widened max ambient {}; got {}",
            DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C,
            eq.max_ambient_temp_c
        );
    }

    #[test]
    fn low_power_hpwh_uef_blend_produces_intermediate_curves() {
        let mut typed = base_typed_config();
        typed.low_power_hpwh = None;
        typed.uniform_energy_factor = Some(4.85);
        typed.compressor_power_w = Some(1_499.4);
        let cfg = equipment_config(typed);
        let e = env(20.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");
        // UEF = 4.85 → blend_factor = (4.85 - 4.8) / 0.2 = 0.25
        assert!(
            matches!(
                eq.cop_curve_selection,
                CopCurveSelection::Blended { weight } if (weight - 0.25).abs() < 1e-6
            ),
            "UEF=4.85 should give a 0.25 blend weight, got {:?}",
            eq.cop_curve_selection
        );
        assert!(
            eq.low_power_cop_curve.is_some(),
            "blending must set low_power_cop_curve"
        );
        assert!(
            eq.low_power_capacity_curve.is_some(),
            "blending must set low_power_capacity_curve"
        );
        // Standard curve should still be the standard coefficients (not replaced).
        assert_eq!(
            eq.capacity_curve.coeffs, DEFAULT_CAPACITY_CURVE,
            "standard capacity curve must remain when blending"
        );
        // Ambient bounds should be widened even during blending.
        assert!(
            (eq.min_ambient_temp_c - DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C).abs() < 1e-3,
            "low-power HPWH must use widened min ambient; got {}",
            eq.min_ambient_temp_c
        );
    }

    #[test]
    fn low_power_hpwh_uef_below_threshold_uses_standard_curves() {
        let mut typed = base_typed_config();
        typed.low_power_hpwh = None;
        typed.uniform_energy_factor = Some(4.0);
        let cfg = equipment_config(typed);
        let e = env(20.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");
        assert!(
            matches!(eq.cop_curve_selection, CopCurveSelection::Standard),
            "UEF=4.0 must not activate blending, got {:?}",
            eq.cop_curve_selection
        );
        assert!(eq.low_power_cop_curve.is_none());
        assert!(eq.low_power_capacity_curve.is_none());
        assert_eq!(eq.capacity_curve.coeffs, DEFAULT_CAPACITY_CURVE);
        assert!(
            (eq.min_ambient_temp_c - DEFAULT_MIN_AMBIENT_TEMP_C).abs() < 1e-3,
            "standard HPWH must use standard min ambient"
        );
    }

    #[test]
    fn low_power_hpwh_explicit_overrides_uef() {
        let mut typed = base_typed_config();
        typed.low_power_hpwh = Some(false);
        typed.uniform_energy_factor = Some(5.0);
        let cfg = equipment_config(typed);
        let e = env(20.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");
        // Explicit false must override auto-detection.
        assert!(matches!(
            eq.cop_curve_selection,
            CopCurveSelection::Standard
        ));
        assert!(eq.low_power_cop_curve.is_none());
        assert!((eq.min_ambient_temp_c - DEFAULT_MIN_AMBIENT_TEMP_C).abs() < 1e-3);
    }

    #[test]
    fn low_power_hpwh_lockout_bounds_respect_widened_range() {
        let mut typed = base_typed_config();
        typed.low_power_hpwh = Some(true);
        typed.uniform_energy_factor = Some(5.0);
        typed.setpoint_c = Some(52.0);
        typed.initial_tank_temp_c = Some(48.0);
        typed.tempering_valve_setpoint_c = None;
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(2.8)).expect("init should succeed");
        // At 2.8°C (within low-power bounds but below standard min), compressor
        // must be allowed to run: standard HPWH would be locked out at this temp.
        let mut ports = ports();
        eq.step(&env(2.8), Duration::from_secs(60), &mut ports)
            .expect("step should succeed");
        assert!(
            eq.compressor_on,
            "low-power HPWH compressor must run at 2.8°C ambient (within widened bounds)"
        );
    }

    #[test]
    fn high_uef_hpwh_produces_lower_compressor_power_than_standard_uef() {
        // Standard HPWH (no low-power)
        let mut standard = base_typed_config();
        standard.low_power_hpwh = None;
        standard.uniform_energy_factor = None;
        standard.cop = Some(3.45);
        standard.compressor_power_w = Some(1_725.0);
        standard.setpoint_c = Some(52.0);
        standard.initial_tank_temp_c = Some(48.0);
        standard.tempering_valve_setpoint_c = None;
        standard.draw_flow_rate_kg_s = Some(0.0);
        standard.backup_enable_offset_c = Some(8.0);
        let cfg_std = equipment_config(standard.clone());
        let mut eq_std = HeatPumpWH::new(cfg_std.clone());
        eq_std
            .init(&cfg_std, &env(19.44))
            .expect("init should succeed");

        // Low-power HPWH (UEF = 5.0)
        let mut lp = standard.clone();
        lp.low_power_hpwh = Some(true);
        lp.uniform_energy_factor = Some(5.0);
        lp.compressor_power_w = Some(1_499.4);
        let cfg_lp = equipment_config(lp);
        let mut eq_lp = HeatPumpWH::new(cfg_lp.clone());
        eq_lp
            .init(&cfg_lp, &env(19.44))
            .expect("init should succeed");

        // Step both at 19.44°C with identical tank temps.
        // Both should be calling for heat with compressor on.
        let mut ports_std = ports();
        let mut ports_lp = ports();
        eq_std
            .step(&env(19.44), Duration::from_secs(60), &mut ports_std)
            .expect("step");
        eq_lp
            .step(&env(19.44), Duration::from_secs(60), &mut ports_lp)
            .expect("step");

        let std_comp_power = eq_std
            .telemetry
            .get(tk::COMPRESSOR_POWER_W)
            .expect("compressor power telemetry");
        let lp_comp_power = eq_lp
            .telemetry
            .get(tk::COMPRESSOR_POWER_W)
            .expect("compressor power telemetry");

        assert!(
            lp_comp_power < std_comp_power,
            "low-power HPWH compressor power ({lp_comp_power} W) must be lower than standard ({std_comp_power} W)"
        );
    }

    #[test]
    fn hpwh_skin_loss_telemetry_populated_after_step() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let config = equipment_config(typed);
        let e = env(15.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &e).expect("init should succeed");
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p)
            .expect("step should succeed");
        let skin_loss = eq.telemetry().get(tk::SKIN_LOSS_W).unwrap_or(0.0);
        assert!(
            skin_loss > 0.0,
            "SKIN_LOSS_W must be positive when tank ({} °C) is hotter than ambient (15 °C); got {skin_loss}",
            55.0
        );
    }

    /// The configured jacket reaches the heat-pump tank as the
    /// OpenStudio-HPXML side-wall conductance, and the per-node conductances
    /// sum back to the resolved `ua_w_k`.
    #[test]
    fn jacket_r_value_reaches_the_tank_as_openstudio_side_wall_ua() {
        let ua_base = 4.0_f64;
        let volume_m3 = 0.2_f64;
        let height_m = 1.0_f64;
        let jacket_r_m2_k_w = hares_physics::units::r_value_ip_to_si(10.0);

        let build = |jacket: Option<f64>| {
            let mut typed = base_typed_config();
            typed.tank_volume_m3 = Some(volume_m3);
            typed.tank_height_m = Some(height_m);
            typed.ua_w_per_k = Some(ua_base);
            typed.jacket_r_value_m2_k_w = jacket;
            let cfg = equipment_config(typed);
            let mut wh = HeatPumpWH::new(cfg.clone());
            wh.init(&cfg, &env(21.0)).expect("init should succeed");
            wh
        };
        let resolved_ua = |wh: &HeatPumpWH| {
            wh.resolved_parameters()
                .iter()
                .find(|p| p.name == "ua_w_k")
                .expect("the heat-pump tank reports ua_w_k")
                .value
        };

        let unjacketed = build(None);
        assert_eq!(resolved_ua(&unjacketed), ua_base);

        let jacketed = build(Some(jacket_r_m2_k_w));
        let diameter_m = (4.0 * volume_m3 / (std::f64::consts::PI * height_m)).sqrt();
        let expected = super::super::openstudio_uncapped_side_wall_ua(
            ua_base,
            height_m,
            diameter_m,
            jacket_r_m2_k_w,
            super::super::FactorySkinInsulation::Standard.pre_skin_r_m2_k_w(),
        );
        let ua = resolved_ua(&jacketed);
        assert!(
            (ua - expected).abs() <= 1e-12,
            "the heat-pump tank jacket must match the OpenStudio-HPXML side-wall oracle \
             {expected}, got {ua}"
        );
        let sum: f64 = jacketed.tank.ua_per_node().iter().sum();
        assert!(
            (sum - ua).abs() <= 1e-12 * ua.abs().max(1.0),
            "the per-node UAs must sum to the resolved ua_w_k: sum={sum}, ua_w_k={ua}"
        );
    }

    /// Reactive-power contract for the HPWH: blended pf 0.97 on the total
    /// electric draw, Q/P = tan(acos(0.97)) at nominal voltage, REACTIVE
    /// declared, and port/CoreOutput/telemetry agree bit-for-bit.
    #[test]
    fn reactive_power_blended_pf_and_channels_agree() {
        let config = config();
        let mut eq = HeatPumpWH::new(config.clone());
        let env = env(21.0);
        eq.init(&config, &env).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "HPWH must declare REACTIVE"
        );
        assert_eq!(eq.zip.pf, 0.97, "class default blended pf");

        let mut ports = ports();
        // Tank starts at 40°C with setpoint 52°C: compressor runs in step().
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let p_w = ports.electrical.load_power_w;
        assert!(p_w > 0.0, "cold tank must run the compressor");
        let q = ports.electrical.reactive_power_var;
        let expected = p_w * 0.97_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-6,
            "Q/P must equal tan(acos(0.97)): q={q}, expected={expected}"
        );
        assert_eq!(
            eq.core_output()
                .flows
                .reactive_power_var
                .expect("Some")
                .to_bits(),
            q.to_bits(),
            "CoreOutput Q must equal port Q"
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::REACTIVE_POWER_KVAR)
                .expect("telemetry Q")
                .to_bits(),
            q.to_bits(),
            "telemetry Q must equal port Q"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("core contract must hold with REACTIVE declared");
    }

    /// Checkpoint round-trip: REACTIVE_POWER_KVAR telemetry must survive
    /// save_state/load_state exactly (bit-for-bit), mirroring the persistence
    /// of ELECTRIC_KW and other per-step telemetry.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let mut eq = HeatPumpWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = HeatPumpWH::new(config());
        restored.init(&config(), &env(21.0)).unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a heat pump WH checkpoint must restore a contract-valid output");
    }

    #[test]
    fn state_round_trip_preserves_reactive_power_var() {
        let mut eq = HeatPumpWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        let pre_save = eq
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("REACTIVE_POWER_KVAR telemetry present");

        let state = eq.save_state().unwrap();

        let mut restored = HeatPumpWH::new(config());
        restored.init(&config(), &env(21.0)).unwrap();
        restored.load_state(&state).unwrap();

        let post_load = restored
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("REACTIVE_POWER_KVAR telemetry restored");
        assert_eq!(
            pre_save.to_bits(),
            post_load.to_bits(),
            "REACTIVE_POWER_KVAR must be bit-identical after save/load round-trip"
        );
    }

    /// The heat-injection fill's edge contracts: zero heat yields an empty
    /// scratch, a non-positive weight sum concentrates all heat at the bottom
    /// node, out-of-tank weights are filtered, and each share is the
    /// normalized weight times the heat (the exact apportionment the physics
    /// parity requires).
    #[test]
    fn heat_injection_fill_preserves_empty_zero_and_bottom_node_fallbacks() {
        // Normalized shares, as `condenser_layout` stores them.
        let weights = [0.0, 0.0, 1.0 / 7.0, 2.0 / 7.0, 0.0, 4.0 / 7.0];
        let q_w = 1_234.567;
        let mut scratch = Vec::with_capacity(weights.len());

        fill_heat_injections(&mut scratch, &weights, q_w, 6);
        assert_eq!(scratch.len(), 3, "only the weighted nodes receive heat");
        for &(node, q) in &scratch {
            let expected = q_w * weights[node];
            assert_eq!(
                q.to_bits(),
                expected.to_bits(),
                "node {node}'s share is the normalized weight times the heat"
            );
        }

        for non_positive_weights in [[0.0; 6].as_slice(), &[-1.0, 0.0, 0.0, 0.0, 0.0, 0.0], &[]] {
            fill_heat_injections(&mut scratch, non_positive_weights, 1_500.0, 6);
            assert_eq!(
                scratch,
                vec![(5, 1_500.0)],
                "non-positive weights {non_positive_weights:?} must fall back to the bottom node"
            );
        }

        fill_heat_injections(&mut scratch, &weights, q_w, 3);
        assert_eq!(scratch.len(), 1, "out-of-tank weights must be filtered");
        assert_eq!(scratch[0].0, 2);
        assert_eq!(
            scratch[0].1.to_bits(),
            (q_w * weights[2]).to_bits(),
            "the remaining in-tank share keeps the exact apportionment"
        );

        fill_heat_injections(&mut scratch, &weights, 0.0, 6);
        assert!(
            scratch.is_empty(),
            "zero heat after an active step must clear stale injections"
        );
    }

    /// The condenser weight layouts are the single OCHRE 12-node calibration,
    /// exact at 1, 2 and 12 nodes and projected by top-down interval overlap
    /// elsewhere, so a 6-node tank coarsens 12-to-6 exactly.
    #[test]
    fn default_condenser_weights_project_the_ochre_calibration() {
        assert!(
            default_condenser_weights(0).is_empty(),
            "a zero-node tank has no layout"
        );
        assert_eq!(default_condenser_weights(1), vec![1.0]);
        assert_eq!(default_condenser_weights(2), vec![0.0, 1.0]);
        assert_eq!(
            default_condenser_weights(6),
            vec![0.0, 0.0, 5.0, 25.0, 45.0, 35.0],
            "the 6-node layout is the exact 12-to-6 coarsening of the OCHRE calibration"
        );
        let reference_12 = [
            0.0, 0.0, 0.0, 0.0, 0.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 5.0,
        ];
        assert_eq!(
            default_condenser_weights(12),
            reference_12.to_vec(),
            "the 12-node layout must preserve the literal OCHRE calibration"
        );
        let (normalized_6, _) = condenser_layout(6);
        assert_eq!(
            normalized_6,
            vec![
                0.0,
                0.0,
                5.0 / 110.0,
                25.0 / 110.0,
                45.0 / 110.0,
                35.0 / 110.0,
            ],
            "the 6-node layout must normalize the exact coarsened weights"
        );
        let (normalized_12, _) = condenser_layout(12);
        assert_eq!(
            normalized_12,
            reference_12.map(|weight| weight / 110.0).to_vec(),
            "the 12-node layout must normalize the literal calibration"
        );

        // The coarsening identity: each 6-node weight is the sum of the two
        // 12-node weights it covers.
        for (i, &weight) in default_condenser_weights(6).iter().enumerate() {
            let pair =
                OCHRE_12NODE_CONDENSER_WEIGHTS[2 * i] + OCHRE_12NODE_CONDENSER_WEIGHTS[2 * i + 1];
            assert_eq!(
                weight, pair,
                "coarse node {i} must coarsen its 12-node pair"
            );
        }

        // Every other valid layout matches the real-valued interval-overlap
        // definition, not only the exact 6-node coarsening pinned above.
        for n in 3..=12 {
            let weights = default_condenser_weights(n);
            for (i, &actual) in weights.iter().enumerate() {
                let expected = 12.0
                    * OCHRE_12NODE_CONDENSER_WEIGHTS
                        .iter()
                        .enumerate()
                        .map(|(j, &reference)| {
                            let coarse = (i as f64 / n as f64, (i + 1) as f64 / n as f64);
                            let fine = (j as f64 / 12.0, (j + 1) as f64 / 12.0);
                            let overlap = (coarse.1.min(fine.1) - coarse.0.max(fine.0)).max(0.0);
                            reference * overlap
                        })
                        .sum::<f64>();
                assert!(
                    (actual - expected).abs() < 1e-12,
                    "node {i} of the {n}-node layout must match interval overlap: \
                     expected {expected}, got {actual}"
                );
            }
            assert!(
                (weights.iter().sum::<f64>() - 110.0).abs() < 1e-12,
                "the {n}-node projection must conserve the reference weight sum"
            );
        }

        // `condenser_layout` normalizes once; every valid layout sums to 1.
        for n_nodes in 1..=12 {
            let (weights, _) = condenser_layout(n_nodes);
            let sum: f64 = weights.iter().sum();
            assert!(
                (sum - 1.0).abs() < 1e-12,
                "the {n_nodes}-node normalized layout must sum to 1, got {sum}"
            );
        }
    }

    /// `condenser_weighted_tank_temp` weights each node by the condenser's
    /// normalized share, so it tracks the lower tank rather than the whole-tank
    /// average.
    #[test]
    fn condenser_weighted_tank_temp_weights_the_injecting_nodes() {
        let (weights, _) = condenser_layout(6);
        let node_temps = [50.0, 50.0, 45.0, 20.0, 10.0, 10.0];
        let weighted = condenser_weighted_tank_temp(&node_temps, &weights);
        let expected = node_temps
            .iter()
            .zip(weights.iter())
            .map(|(temp, weight)| temp * weight)
            .sum::<f64>();
        assert!(
            (weighted - expected).abs() < 1e-12,
            "the condenser-weighted temperature must be the share-weighted mean"
        );
        assert!(
            weighted < weighted_average_tank_temp(&node_temps, &[1.0; 6]),
            "the condenser-weighted temperature must sit below the whole-tank average"
        );
        assert_eq!(
            condenser_weighted_tank_temp(&node_temps, &[]),
            0.0,
            "an empty layout has no weighted temperature"
        );
    }

    /// A stratified post-draw tank whose lower nodes sit below 20 C senses its
    /// condenser-weighted temperature, so COP and capacity match the
    /// biquadratic evaluated there rather than clamped up to 20 C, while
    /// `TANK_AVG_TEMP_C` stays the volume-weighted whole-tank average.
    #[test]
    fn condenser_weighted_sensing_avoids_the_twenty_degree_clamp() {
        let e = env_with_wet_bulb(30.0, 25.0);

        for tank_nodes in [6u8, 12] {
            let n_nodes = tank_nodes as usize;
            let mut typed = base_typed_config();
            typed.tank_nodes = Some(tank_nodes);
            typed.initial_tank_temp_c = Some(45.0);
            typed.setpoint_c = Some(55.0);
            typed.draw_flow_rate_kg_s = Some(0.0);
            typed.cop_curve_is_normalized = Some(false);
            typed.cop = Some(DEFAULT_RATED_COP);
            let cfg = equipment_config(typed);

            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &e).expect("init should succeed");

            // Warm top half, cold bottom half well below the old 20 C clamp.
            for (i, temp) in eq.tank.node_temps_mut().iter_mut().enumerate() {
                *temp = if i < n_nodes / 2 { 45.0 } else { 12.0 };
            }
            let pre_step_temps = eq.tank.node_temps().to_vec();
            let sensing = condenser_weighted_tank_temp(&pre_step_temps, &eq.condenser_node_weights);
            assert!(
                sensing < 20.0,
                "the {tank_nodes}-node condenser temperature must be below the old clamp, got {sensing}"
            );

            // Reconstruct the step's exact inlet wet-bulb to evaluate the
            // analytical expectation the telemetry must match.
            let wet_bulb_c = hares_physics::psychrometrics::zone_wet_bulb_c(
                &e.zones[0],
                e.weather.pressure_pa(),
            );
            let expected_cop =
                (eq.active_cop_at(wet_bulb_c, sensing) * eq.cop_scale).clamp(0.0, 8.0);
            let expected_cap = eq.active_capacity_at(wet_bulb_c, sensing).max(0.0);
            // The old (20, 70) domain would have sensed 20 C instead.
            let clamped_cop = (eq.active_cop_at(wet_bulb_c, 20.0) * eq.cop_scale).clamp(0.0, 8.0);
            assert!(
                (expected_cop - clamped_cop).abs() > 0.1,
                "the sub-20 C sensing must move COP enough to prove the clamp is gone"
            );

            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

            let cop = eq.telemetry().get(tk::COP).unwrap();
            let cap = eq.telemetry().get(tk::CAP_MULT).unwrap();
            assert!(
                (cop - expected_cop).abs() < 1e-9,
                "{tank_nodes}-node COP {cop} must match the condenser-weighted evaluation {expected_cop}"
            );
            assert!(
                (cap - expected_cap).abs() < 1e-9,
                "{tank_nodes}-node capacity {cap} must match the condenser-weighted evaluation {expected_cap}"
            );

            // The whole-tank telemetry stays the volume-weighted average, which
            // sits above the condenser-weighted sensing on this stratified tank.
            let tank_avg = eq.telemetry().get(tk::TANK_AVG_TEMP_C).unwrap();
            let expected_avg =
                weighted_average_tank_temp(eq.tank.node_temps(), eq.tank.node_volumes_m3());
            assert!(
                (tank_avg - expected_avg).abs() < 1e-12,
                "{tank_nodes}-node TANK_AVG_TEMP_C {tank_avg} must stay the whole-tank average {expected_avg}"
            );
            assert!(
                tank_avg > sensing,
                "the whole-tank average must sit above the condenser-weighted sensing"
            );
        }
    }

    /// Initialization preallocates the heat-injection scratch, so every active
    /// step, including the first, allocates nothing across the complete step.
    #[test]
    fn hpwh_active_steps_are_allocation_free() {
        for tank_nodes in [1, 2, 6, 12] {
            let mut typed = base_typed_config();
            typed.tank_nodes = Some(tank_nodes);
            let config = equipment_config(typed);
            let mut eq = HeatPumpWH::new(config.clone());
            let e = env(21.0);
            eq.init(&config, &e).unwrap();

            let mut p = ports();
            for step in 0..4 {
                let before = hares_types::alloc_count::thread_allocations()
                    .expect("the unit-test allocator is installed");
                eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
                let after = hares_types::alloc_count::thread_allocations()
                    .expect("the unit-test allocator is installed");
                assert_eq!(
                    after,
                    before,
                    "the {tank_nodes}-node active step {step} allocated {} times",
                    after.saturating_sub(before)
                );
                assert!(
                    eq.compressor_on,
                    "the {tank_nodes}-node fixture must actively heat"
                );
            }
        }
    }

    /// `HpwhState` v7 round-trips byte-identically (the runtime usage
    /// multiplier rides beside the fixture-draw and mains schedule
    /// positions), the restored unit steps on with bit-identical physics and
    /// allocation-free steps, and a legacy v5 blob is refused.
    #[test]
    fn checkpoint_round_trips_byte_identically_and_steps_remain_allocation_free() {
        // A v5 blob from before the schedule-source positions were added
        // pins the refusal contract: a deliberate schema change requires a
        // new checkpoint version rather than an update to this fixture.
        const V5_AFTER_ONE_ACTIVE_STEP: &[u8] = &[
            5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 74, 64, 0, 0, 0, 0, 0, 0, 0, 64, 1, 0, 0, 0, 0, 0, 0, 0,
            240, 63, 0, 0, 0, 0, 0, 0, 240, 63, 0, 0, 0, 0, 0, 0, 240, 63, 0, 0, 57, 1, 0, 0, 0, 6,
            54, 80, 75, 82, 66, 19, 68, 64, 54, 80, 75, 82, 66, 19, 68, 64, 54, 80, 75, 82, 66, 19,
            68, 64, 54, 80, 75, 82, 66, 19, 68, 64, 76, 135, 103, 211, 160, 255, 67, 64, 71, 165,
            165, 184, 103, 255, 67, 64, 248, 116, 177, 234, 231, 188, 137, 163, 173, 12, 68, 64,
            127, 240, 165, 118, 28, 118, 1, 64, 152, 227, 168, 201, 235, 226, 241, 63, 158, 93,
            123, 3, 215, 76, 132, 64, 1, 158, 93, 123, 3, 215, 76, 132, 64, 5, 198, 168, 171, 205,
            89, 100, 64, 158, 93, 123, 3, 215, 52, 131, 64, 0, 0, 0, 0, 0, 0, 0, 0, 206, 119, 40,
            157, 1, 183, 134, 64, 0, 0, 0, 0, 0, 0, 0, 128, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 78, 64, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 240, 63, 0, 0, 154, 63, 226, 116,
        ];

        let config = config();
        let e = env(21.0);

        // The legacy v5 payload is refused, naming the version mismatch.
        let mut legacy = HeatPumpWH::new(config.clone());
        legacy.init(&config, &e).unwrap();
        let err = legacy
            .load_state(V5_AFTER_ONE_ACTIVE_STEP)
            .expect_err("a v5 checkpoint must be refused");
        let shown = err.to_string();
        assert!(
            shown.contains("version mismatch")
                && shown.contains("blob=5")
                && shown.contains("expected=7"),
            "the refusal names the version mismatch: {shown}"
        );

        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &e).unwrap();
        let mut p_warm = ports();
        eq.step(&e, Duration::from_secs(60), &mut p_warm).unwrap();
        let checkpoint = eq.save_state().unwrap();
        assert_eq!(
            &checkpoint[..4],
            &7u32.to_le_bytes(),
            "the checkpoint carries the v7 token"
        );

        let mut restored = HeatPumpWH::new(config.clone());
        restored.init(&config, &e).unwrap();
        restored.load_state(&checkpoint).unwrap();
        assert_eq!(
            restored.save_state().unwrap(),
            checkpoint,
            "a loaded checkpoint must re-save byte-identically (no schema drift)"
        );

        // Both units now take an identical step: the restored one must match
        // the original bit for bit, with no allocation in either complete step.
        // Fresh port slots on both sides: the comparison must see only the
        // step's own contribution, not the warm-up step's residue.
        let mut p = ports();
        let mut p_restored = ports();
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test allocator is installed");
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        restored
            .step(&e, Duration::from_secs(60), &mut p_restored)
            .unwrap();
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test allocator is installed");
        assert_eq!(
            after,
            before,
            "the original and restored steps allocated {} times",
            after.saturating_sub(before)
        );

        for (node, (original, restored)) in eq
            .tank
            .node_temps()
            .iter()
            .zip(restored.tank.node_temps())
            .enumerate()
        {
            assert_eq!(
                original.to_bits(),
                restored.to_bits(),
                "tank node {node} must be bit-identical after the checkpoint round-trip"
            );
        }
        assert_eq!(eq.telemetry().len(), restored.telemetry().len());
        for (key, original) in eq.telemetry().iter() {
            let restored = restored.telemetry().get(key).expect("telemetry restored");
            assert_eq!(
                original.to_bits(),
                restored.to_bits(),
                "{key} must be bit-identical after the checkpoint round-trip"
            );
        }
        assert_eq!(
            p.electrical.load_power_w.to_bits(),
            p_restored.electrical.load_power_w.to_bits(),
            "the stepped electrical draw must be bit-identical after the round-trip"
        );
    }

    /// The tempered fixture draw and the mains temperature resolve per step
    /// from their schedule columns: a changed column value moves the reported
    /// draw and the fluid port's return temperature, and the source-resolving
    /// step allocates nothing.
    #[test]
    fn schedule_sources_drive_per_step_draws_and_mains_temperature() {
        use hares_types::{BoundaryPolicy, DomainUpdate, SCHEDULE_DOMAIN_ID, ScheduleSourceConfig};

        let mut typed = base_typed_config();
        typed.draw_flow_rate_source = Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        typed.mains_temp_c_source = Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 1,
            boundary: BoundaryPolicy::Clamp,
        });
        let config = equipment_config(typed);

        // Init reads a finite weather mains temperature; the step resolves the
        // schedule columns when the weather carries none, the fallback path the
        // production injection uses.
        let init_env = env(21.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &init_env).unwrap();

        let mut step_env = env(21.0);
        step_env.weather.mains_temp_c = f64::NAN;
        step_env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(vec![0.02, 12.0]),
            interzone_exchanges: Vec::new(),
        });

        let mut p_first = ports();
        eq.step(&step_env, Duration::from_secs(60), &mut p_first)
            .unwrap();
        let draw_first = eq
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        assert!(
            (draw_first - 0.02).abs() < 1e-12,
            "the first row's draw drives the step: {draw_first}"
        );
        assert!(
            (p_first.fluid[0].mean_return_temp_c - 12.0).abs() < 1e-9,
            "the first row's mains temperature reaches the fluid port: {}",
            p_first.fluid[0].mean_return_temp_c
        );

        // The next row moves the draw and the mains, and resolving both
        // production-style column sources allocates nothing.
        step_env.current_time += ChronoDuration::minutes(60);
        step_env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(vec![0.05, 24.0]),
            interzone_exchanges: Vec::new(),
        });
        let mut p_second = ports();
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test allocator is installed");
        eq.step(&step_env, Duration::from_secs(60), &mut p_second)
            .unwrap();
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test allocator is installed");
        assert_eq!(
            after,
            before,
            "a schedule-column-resolving step allocated {} times",
            after.saturating_sub(before)
        );
        let draw_second = eq
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        assert!(
            (draw_second - 0.05).abs() < 1e-12,
            "the second row's draw drives the step: {draw_second}"
        );
        assert!(
            (p_second.fluid[0].mean_return_temp_c - 24.0).abs() < 1e-9,
            "the second row's mains temperature reaches the fluid port: {}",
            p_second.fluid[0].mean_return_temp_c
        );
        assert!(
            draw_second > draw_first,
            "the draw follows the schedule rather than the init value"
        );
    }

    /// Scheduled fixture flow and mains temperature must reach the tank draw,
    /// not only telemetry and the fluid port. Identical units start at 40 C,
    /// below the tempered-delivery target, so both drawing units remove the
    /// same tank volume and isolate the incoming mains temperature.
    #[test]
    fn scheduled_draw_and_mains_temperature_reach_tank_physics() {
        use hares_types::{BoundaryPolicy, DomainUpdate, SCHEDULE_DOMAIN_ID, ScheduleSourceConfig};

        let tank_avg_after_step = |draw_kg_s: f64, mains_temp_c: f64| {
            let mut typed = base_typed_config();
            typed.draw_flow_rate_source = Some(ScheduleSourceConfig::ColumnRef {
                col_idx: 0,
                boundary: BoundaryPolicy::Clamp,
            });
            typed.mains_temp_c_source = Some(ScheduleSourceConfig::ColumnRef {
                col_idx: 1,
                boundary: BoundaryPolicy::Clamp,
            });
            let config = equipment_config(typed);
            let init_env = env(21.0);
            let mut eq = HeatPumpWH::new(config.clone());
            eq.init(&config, &init_env).unwrap();

            let mut step_env = env(21.0);
            step_env.weather.mains_temp_c = f64::NAN;
            step_env.domains.schedule.set_from(&DomainUpdate {
                domain_id: SCHEDULE_DOMAIN_ID,
                zone_temperatures_c: Vec::new(),
                custom_payload: Some(vec![draw_kg_s, mains_temp_c]),
                interzone_exchanges: Vec::new(),
            });
            let mut p = ports();
            eq.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
            eq.telemetry()
                .get(tk::TANK_AVG_TEMP_C)
                .expect("tank average")
        };

        let no_draw = tank_avg_after_step(0.0, 10.0);
        let cold_mains = tank_avg_after_step(0.05, 6.0);
        let warm_mains = tank_avg_after_step(0.05, 24.0);
        assert!(
            warm_mains < no_draw,
            "the scheduled fixture draw must cool the tank: draw={warm_mains}, no draw={no_draw}"
        );
        assert!(
            cold_mains < warm_mains,
            "colder scheduled mains must cool the drawn tank more: cold={cold_mains}, warm={warm_mains}"
        );
    }

    /// The per-step mains temperature follows the weather when it is finite:
    /// a step under a different weather mains temperature moves the fluid
    /// port's return temperature, rather than the init-time value freezing
    /// for the whole run.
    #[test]
    fn weather_mains_temperature_tracks_each_step() {
        let mut typed = base_typed_config();
        typed.draw_flow_rate_kg_s = Some(0.05);
        let config = equipment_config(typed);

        let init_env = env(21.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &init_env).unwrap();

        let mut cold_env = env(21.0);
        cold_env.weather.mains_temp_c = 6.0;
        let mut p_cold = ports();
        eq.step(&cold_env, Duration::from_secs(60), &mut p_cold)
            .unwrap();
        assert!(
            (p_cold.fluid[0].mean_return_temp_c - 6.0).abs() < 1e-9,
            "the step's weather mains temperature reaches the fluid port: {}",
            p_cold.fluid[0].mean_return_temp_c
        );

        let mut warm_env = env(21.0);
        warm_env.weather.mains_temp_c = 24.0;
        let mut p_warm = ports();
        eq.step(&warm_env, Duration::from_secs(60), &mut p_warm)
            .unwrap();
        assert!(
            (p_warm.fluid[0].mean_return_temp_c - 24.0).abs() < 1e-9,
            "the next step's weather mains temperature reaches the fluid port: {}",
            p_warm.fluid[0].mean_return_temp_c
        );
    }

    /// `reset_stochastic_state` rewinds all three schedule sources (the
    /// fixture draw, the mains temperature and the appliance draw): the first
    /// step after the reset replays the first step's samples.
    #[test]
    fn reset_stochastic_state_rewinds_all_three_schedule_sources() {
        use hares_types::{DayFilter, DistributionKind, ScheduleSourceConfig, TimeWindow};

        let noisy = || ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                0.03,
                DistributionKind::LogNormal {
                    mu: 0.0,
                    sigma: 0.5,
                },
                Some(0.0),
                None,
            )],
            default: Some(0.03),
            seed: None,
        };
        let mut typed = base_typed_config();
        typed.draw_flow_rate_source = Some(noisy());
        typed.mains_temp_c_source = Some(noisy());
        typed.appliance_draw_flow_rate_source = Some(noisy());
        let config = equipment_config(typed);

        let init_env = env(21.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &init_env).unwrap();

        let mut step_env = env(21.0);
        step_env.weather.mains_temp_c = f64::NAN;

        let mut p_first = ports();
        eq.step(&step_env, Duration::from_secs(60), &mut p_first)
            .unwrap();
        let first_draw = eq
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        let first_mains = p_first.fluid[0].mean_return_temp_c;

        // Advance every source's stream, then rewind them.
        for _ in 0..4 {
            step_env.current_time += ChronoDuration::minutes(1);
            let mut p = ports();
            eq.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
        }
        eq.reset_stochastic_state();

        let mut p_reset = ports();
        eq.step(&step_env, Duration::from_secs(60), &mut p_reset)
            .unwrap();
        let reset_draw = eq
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        assert_eq!(
            reset_draw.to_bits(),
            first_draw.to_bits(),
            "the fixture and appliance draw sources rewind to their seeds"
        );
        assert_eq!(
            p_reset.fluid[0].mean_return_temp_c.to_bits(),
            first_mains.to_bits(),
            "the mains temperature source rewinds to its seed"
        );
    }

    /// The fixture-draw and mains schedule positions ride in the checkpoint:
    /// a restore continues both streams where the saved run left them, so the
    /// restored run's next step draws the saved run's next samples.
    #[test]
    fn checkpoint_restore_continues_the_schedule_source_cursors() {
        use hares_types::{DayFilter, DistributionKind, ScheduleSourceConfig, TimeWindow};

        let noisy = || ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                0.03,
                DistributionKind::LogNormal {
                    mu: 0.0,
                    sigma: 0.5,
                },
                Some(0.0),
                None,
            )],
            default: Some(0.03),
            seed: None,
        };
        let mut typed = base_typed_config();
        typed.draw_flow_rate_source = Some(noisy());
        typed.mains_temp_c_source = Some(noisy());
        let config = equipment_config(typed);

        let init_env = env(21.0);
        let mut eq = HeatPumpWH::new(config.clone());
        eq.init(&config, &init_env).unwrap();

        let mut step_env = env(21.0);
        step_env.weather.mains_temp_c = f64::NAN;

        // Advance both streams a few steps, then checkpoint.
        for _ in 0..3 {
            let mut p = ports();
            eq.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
            step_env.current_time += ChronoDuration::minutes(1);
        }
        let saved = eq.save_state().unwrap();

        // The saved run's next step samples.
        let mut p_saved = ports();
        eq.step(&step_env, Duration::from_secs(60), &mut p_saved)
            .unwrap();
        let saved_draw = eq
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        let saved_mains = p_saved.fluid[0].mean_return_temp_c;

        // The restored run's next step: both sources continue, not rewind.
        let mut restored = HeatPumpWH::new(config.clone());
        restored.init(&config, &init_env).unwrap();
        restored.load_state(&saved).unwrap();
        assert_eq!(
            restored.save_state().unwrap(),
            saved,
            "the stateful schedule cursors must re-save byte-identically"
        );
        let mut p_restored = ports();
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test allocator is installed");
        restored
            .step(&step_env, Duration::from_secs(60), &mut p_restored)
            .unwrap();
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test allocator is installed");
        assert_eq!(
            after,
            before,
            "the restored stateful schedule step allocated {} times",
            after.saturating_sub(before)
        );
        let restored_draw = restored
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        assert_eq!(
            restored_draw.to_bits(),
            saved_draw.to_bits(),
            "the restored run's next draw must be the saved run's next draw"
        );
        assert_eq!(
            p_restored.fluid[0].mean_return_temp_c.to_bits(),
            saved_mains.to_bits(),
            "the restored run's next mains temperature must be the saved run's next"
        );
    }

    /// Rule R1 regression: the power factor affects only Q. Twin instances:
    /// one with the class pf 0.97, one with a constant-power sidecar
    /// override (pf 0 sentinel): must produce bit-identical real power at
    /// every step and voltage.
    #[test]
    fn real_power_follows_the_row_and_reactive_follows_pf() {
        let config_pf = config();
        let mut config_nopf = config();
        config_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let mut eq_pf = HeatPumpWH::new(config_pf.clone());
        let mut eq_nopf = HeatPumpWH::new(config_nopf.clone());
        let mut env = env(21.0);
        eq_pf.init(&config_pf, &env).unwrap();
        eq_nopf.init(&config_nopf, &env).unwrap();

        let mut any_reactive = false;
        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            env.grid.voltage_pu = *v;
            let mut ports_pf = ports();
            let mut ports_nopf = ports();
            eq_pf
                .step(&env, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&env, Duration::from_secs(60), &mut ports_nopf)
                .unwrap();
            // The recorded deep-sag decision: the pf twin's draw evaluates
            // its row's real polynomial at the ACTUAL bus voltage, so the
            // twins agree bitwise at the reference voltage while they are
            // still on the same trajectory (the first step), and the
            // row's response leaves the constant-power twin's flat line
            // off nominal. After the first off-nominal step the twins'
            // tank temperatures diverge (the row-governed twin delivers a
            // different heat), so later steps are not pairwise comparable.
            if i == 0 {
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step 0 (v={v}): at the reference voltage the twins must agree bitwise"
                );
            } else if *v != 1.0 {
                assert_ne!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): the row-governed draw must leave the \
                     constant-power twin's flat line"
                );
            }
            assert_eq!(
                ports_nopf.electrical.reactive_power_var, 0.0,
                "pf-0 twin must produce zero reactive power"
            );
            if ports_pf.electrical.reactive_power_var != 0.0 {
                any_reactive = true;
            }
            env.current_time += ChronoDuration::minutes(1);
        }
        assert!(
            any_reactive,
            "the pf 0.97 twin must produce reactive power while heating"
        );
    }

    /// Grid outage: compressor, backup element, and standby parasitic have no
    /// supply power, so no heat may enter the tank while the meter reads
    /// zero. The tank must evolve bit-identically to a twin whose unit is
    /// forced Off, and heating must resume once the grid is restored.
    #[test]
    fn grid_outage_blocks_hpwh_heat_and_recovers_after_restoration() {
        let cfg = config();
        let base_env = env(21.0);
        let mut hp_outage = HeatPumpWH::new(cfg.clone());
        hp_outage.init(&cfg, &base_env).unwrap();
        let mut hp_off = HeatPumpWH::new(cfg.clone());
        hp_off.init(&cfg, &base_env).unwrap();
        hp_off
            .apply_control_unchecked(&hares_types::ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Off,
            })
            .unwrap();

        let mut env_outage = env(21.0);
        env_outage.grid.voltage_pu = 0.0;
        for step in 0..30 {
            let mut p_outage = ports();
            let mut p_off = ports();
            hp_outage
                .step(&env_outage, Duration::from_secs(60), &mut p_outage)
                .unwrap();
            hp_off
                .step(&base_env, Duration::from_secs(60), &mut p_off)
                .unwrap();
            assert_eq!(
                p_outage.electrical.load_power_w, 0.0,
                "step {step}: no electric draw during outage (incl. parasitic)"
            );
            assert_eq!(p_outage.electrical.reactive_power_var, 0.0);
            for (a, b) in hp_outage
                .tank
                .node_temps()
                .iter()
                .zip(hp_off.tank.node_temps())
            {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "step {step}: outage tank must evolve exactly like a forced-off tank"
                );
            }
        }

        // Restoration: tank is below setpoint, the compressor fires again
        // (min_off_time is 0 in this config).
        let mut p = ports();
        hp_outage
            .step(&base_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert!(
            p.electrical.load_power_w > 0.0,
            "heating must resume after grid restoration"
        );
    }

    fn ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            electrical: Default::default(),
            fuel: Default::default(),
            fluid: vec![hares_types::FluidAccumulator::new(
                hares_types::LoopId(1),
                hares_types::FluidType::Water,
            )],
            custom: vec![],
            humidity: vec![],
            electrical_sub_buses: Vec::new(),
        }
    }

    fn env_with_wet_bulb(zone_temp_c: f64, wet_bulb_c: f64) -> EnvironmentState {
        env_with_wet_bulb_at_pressure(zone_temp_c, wet_bulb_c, 101.325)
    }

    /// A one-zone environment whose resolved zone wet bulb is `wet_bulb_c` at
    /// `pressure_kpa`: the humidity ratio is derived from the same
    /// psychrometer equation the equipment's inlet solve inverts, so the
    /// asserted `zone_wet_bulb_c` holds at the stated pressure.
    fn env_with_wet_bulb_at_pressure(
        zone_temp_c: f64,
        wet_bulb_c: f64,
        pressure_kpa: f64,
    ) -> EnvironmentState {
        // Compute the humidity_ratio needed so that zone_wet_bulb_c() returns
        // the target wet_bulb_c at this temperature and pressure.
        let pressure_pa = pressure_kpa * 1_000.0;
        let humidity_ratio = hares_physics::psychrometrics::humidity_ratio_from_twb(
            zone_temp_c,
            wet_bulb_c,
            pressure_pa,
        );
        let mut environment = env(zone_temp_c);
        environment.zones[0].humidity_ratio = humidity_ratio;
        environment.weather.pressure_kpa = pressure_kpa;
        environment
    }

    #[test]
    fn draw_volume_uses_the_post_step_tank_density() {
        let mut typed = base_typed_config();
        typed.setpoint_c = Some(40.0);
        typed.initial_tank_temp_c = Some(52.0);
        typed.draw_flow_rate_kg_s = Some(0.1);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();

        eq.step(&env(24.0), Duration::from_secs(60), &mut ports())
            .unwrap();

        assert!(eq.tank.node_temps()[0] < 52.0);
        let draw_kg_s = eq.telemetry().get(tk::DRAW_FLOW_RATE_KG_S).unwrap();
        let expected_l =
            draw_kg_s * 60.0 / hares_physics::water_density_kg_m3(eq.tank.node_temps()[0]) * 1000.0;
        assert_eq!(
            eq.draw_tracker.current_hour_volume_l.to_bits(),
            expected_l.to_bits()
        );
    }

    /// The draw-volume observer bins by the civil hour: at 2026-01-31 23:30
    /// standard the bin is hour 23; with a +1 h DST offset the civil clock
    /// rolls to hour 0.
    #[test]
    fn civil_time_shifts_draw_volume_hour_bin() {
        let config = config();
        let mut eq = HeatPumpWH::new(config.clone());
        let mut env = env(24.0);
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid");
        eq.init(&config, &env).unwrap();

        let mut ports = ports();
        env.dst_offset_secs = 0;
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(eq.draw_tracker.last_hour, Some(23));

        env.dst_offset_secs = 3600;
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            eq.draw_tracker.last_hour,
            Some(0),
            "the draw-volume bin must follow the civil hour"
        );
    }

    #[test]
    fn zone_thermal_port_is_negative_when_compressor_runs() {
        let mut eq = HeatPumpWH::new(config());
        eq.init(&config(), &env(24.0)).unwrap();

        let mut p = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut p)
            .unwrap();

        assert!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(0.0) > 0.0);
        assert!(p.thermal[0].sensible_gain_w < 0.0);
    }

    /// zone_heat_extraction_w = comp*COP - comp (heat moved from zone to tank by HP).
    /// This is separate from fan/parasitic and ER contributions.
    #[test]
    fn hpwh_energy_balance_holds_each_step() {
        let mut eq = HeatPumpWH::new(config());
        eq.init(&config(), &env(24.0)).unwrap();

        let mut p = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let cop = eq.telemetry().get(tk::COP).unwrap();
        let comp = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
        let extracted = eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap();

        // extracted = delivered_hp - comp = comp * cop - comp = comp * (cop - 1)
        let expected_extraction = comp * (cop - 1.0);
        assert!(
            (extracted - expected_extraction).abs() < 1e-6,
            "zone extraction should be comp*(COP-1): {extracted} vs {expected_extraction}"
        );
    }

    // --- Regression tests for bug fixes ---

    /// Same dry-bulb temperature but different wet-bulb temperatures must produce
    /// different COP values, confirming the curve uses wet-bulb not dry-bulb.
    #[test]
    fn wet_bulb_cop_differs_with_same_dry_bulb_different_humidity() {
        let dry_bulb_c = 24.0;
        // Low humidity → low wet-bulb (~14°C at 24°C DB)
        let env_low_wb = env_with_wet_bulb(dry_bulb_c, 14.0);
        // High humidity → high wet-bulb (~20°C at 24°C DB, ~80% RH)
        let env_high_wb = env_with_wet_bulb(dry_bulb_c, 20.0);

        let mut eq_low = HeatPumpWH::new(config());
        eq_low.init(&config(), &env_low_wb).unwrap();
        let mut p_low = ports();
        eq_low
            .step(&env_low_wb, Duration::from_secs(60), &mut p_low)
            .unwrap();
        let cop_low_wb = eq_low.telemetry().get(tk::COP).unwrap();

        let mut eq_high = HeatPumpWH::new(config());
        eq_high.init(&config(), &env_high_wb).unwrap();
        let mut p_high = ports();
        eq_high
            .step(&env_high_wb, Duration::from_secs(60), &mut p_high)
            .unwrap();
        let cop_high_wb = eq_high.telemetry().get(tk::COP).unwrap();

        // Higher wet-bulb → more available enthalpy → higher COP.
        // The default COP curve has a positive first-order wet-bulb coefficient.
        assert!(
            cop_high_wb > cop_low_wb,
            "COP at WB=20°C ({cop_high_wb:.4}) should exceed COP at WB=14°C ({cop_low_wb:.4})"
        );
    }

    fn placed_config(zone_id: Option<u16>, zone_type: &str) -> EquipmentConfig {
        let typed = HeatPumpWaterHeaterConfig {
            zone_id,
            zone_type: Some(zone_type.to_string()),
            ..base_typed_config()
        };
        equipment_config(typed)
    }

    /// COP after one step from the shared cold-tank start.
    fn cop_after_one_step(cfg: &EquipmentConfig, e: &EnvironmentState) -> f64 {
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(cfg, e).unwrap();
        let mut p = ports();
        eq.step(e, Duration::from_secs(60), &mut p).unwrap();
        eq.telemetry().get(tk::COP).unwrap()
    }

    /// "Other housing unit" is the neighbouring unit's conditioned air, so a
    /// heat pump water heater placed there must see the same evaporator
    /// inlet (dry-bulb and wet-bulb) as one placed in the conditioned zone,
    /// and so run at the same COP.
    #[test]
    fn hpwh_other_housing_unit_runs_on_the_conditioned_zone_air() {
        let mut e = env_with_wet_bulb(22.0, 14.0);
        // The conditioned zone's air, as the environment manager publishes
        // it for the "other housing unit" placement.
        e.ambient_other_space_c.other_housing_unit = Some(hares_types::AmbientAirTemps {
            dry_bulb_c: e.zones[0].temperature_c,
            wet_bulb_c: hares_physics::psychrometrics::zone_wet_bulb_c(
                &e.zones[0],
                e.weather.pressure_pa(),
            ),
        });
        let zone_cop = cop_after_one_step(&placed_config(Some(1), "conditioned space"), &e);
        let housing_cop = cop_after_one_step(&placed_config(None, "other housing unit"), &e);
        assert!(
            (zone_cop - housing_cop).abs() < 1e-9,
            "other housing unit COP {housing_cop:.6} must equal the conditioned-zone \
             COP {zone_cop:.6}: both draw the conditioned zone's air"
        );
    }

    /// An outside heat pump water heater draws outdoor air: its COP must
    /// follow the outdoor wet-bulb, the same as a unit in a zone holding the
    /// same dry-bulb and wet-bulb.
    #[test]
    fn hpwh_outside_runs_on_the_outdoor_wet_bulb() {
        let mut e = env_with_wet_bulb(30.0, 21.0);
        e.weather.outdoor_temp_c = 30.0;
        e.weather.outdoor_humidity_ratio = e.zones[0].humidity_ratio;
        e.weather.outdoor_wet_bulb_c =
            hares_physics::psychrometrics::zone_wet_bulb_c(&e.zones[0], e.weather.pressure_pa());
        let zone_cop = cop_after_one_step(&placed_config(Some(1), "conditioned space"), &e);
        let outside_cop = cop_after_one_step(&placed_config(None, "outside"), &e);
        assert!(
            (zone_cop - outside_cop).abs() < 1e-6,
            "outside COP {outside_cop:.6} must equal the COP at the same outdoor \
             dry-bulb and wet-bulb {zone_cop:.6}"
        );
    }

    /// Measurement of the evaporator-moisture rule for a heat pump water
    /// heater in "other heated space" on a winter hour: conditioned zone
    /// 22 °C / 40 % RH, outdoors 0 °C / 80 % RH, sea-level pressure. The
    /// 50/50 dry-bulb blend, 11 °C, rises to the 20 °C floor. HARES blends
    /// the humidity ratio, which conserves vapour (ASHRAE Fundamentals 2021
    /// ch. 1 adiabatic mixing), and holds it through the floor; OS-HPXML
    /// averages the relative humidities to 60 % and applies that at 20 °C
    /// (waterheater.rb `apply_hpwh_loc_temp_rh_sensors`). The vapour-
    /// conserving inlet is 3.8 K lower in wet-bulb (11.33 °C against
    /// 15.14 °C) and, from the shared cold-tank start, runs the default COP
    /// curve 9.3 % below the RH-average inlet.
    #[test]
    fn hpwh_winter_cop_under_the_vapour_conserving_blend_against_the_rh_average() {
        use hares_physics::psychrometrics::{
            EPSILON, saturation_pressure_pa, wet_bulb_from_humidity_ratio,
        };
        let p_pa = 101_325.0;
        let humidity_ratio = |t_c: f64, rh: f64| {
            let p_v = rh * saturation_pressure_pa(t_c);
            EPSILON * p_v / (p_pa - p_v)
        };
        let blended_w = 0.5 * humidity_ratio(22.0, 0.4) + 0.5 * humidity_ratio(0.0, 0.8);
        let vapour_conserving_wb = wet_bulb_from_humidity_ratio(20.0, blended_w, p_pa);
        let rh_average_wb = wet_bulb_from_humidity_ratio(20.0, humidity_ratio(20.0, 0.6), p_pa);
        let cop_at = |wet_bulb_c: f64| {
            let mut e = env_with_wet_bulb(22.0, 14.0);
            e.ambient_other_space_c.other_heated_space = Some(hares_types::AmbientAirTemps {
                dry_bulb_c: 20.0,
                wet_bulb_c,
            });
            cop_after_one_step(&placed_config(None, "other heated space"), &e)
        };
        let cop_ratio = cop_at(vapour_conserving_wb) / cop_at(rh_average_wb);
        assert!(
            (vapour_conserving_wb - 11.33).abs() < 0.01 && (rh_average_wb - 15.14).abs() < 0.01,
            "wet-bulbs {vapour_conserving_wb:.3} °C (vapour-conserving) and \
             {rh_average_wb:.3} °C (RH average)"
        );
        assert!(
            (cop_ratio - 0.907).abs() < 0.001,
            "COP ratio vapour-conserving / RH average {cop_ratio:.4}"
        );
    }

    /// The wall share of the HPWH sensible gain is an OCHRE construct for
    /// the living zone's partition walls; OS-HPXML places every HPWH gain
    /// convectively in the zone air. With no explicit value the share is
    /// zero, whatever the location text says.
    #[test]
    fn hpwh_wall_heat_default_is_zero_without_an_explicit_value() {
        for location in [
            "basement - conditioned",
            "crawlspace - conditioned",
            "garage - conditioned",
            "conditioned space",
        ] {
            let cfg = equipment_config(HeatPumpWaterHeaterConfig {
                zone_id: Some(1),
                zone_type: Some(location.to_string()),
                wall_heat_fraction: None,
                ..base_typed_config()
            });
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &env(24.0)).unwrap();
            assert_eq!(
                eq.wall_heat_fraction, 0.0,
                "{location}: unset wall_heat_fraction must default to 0.0"
            );
        }
    }

    /// A wall share needs a modeled zone's wall to land on; an explicit
    /// non-zero share for a placement with no modeled zone is a config error.
    #[test]
    fn hpwh_rejects_a_wall_share_in_a_location_with_no_modeled_zone() {
        let typed = HeatPumpWaterHeaterConfig {
            zone_id: None,
            zone_type: Some("other heated space".to_string()),
            wall_heat_fraction: Some(0.5),
            ..base_typed_config()
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(24.0))
            .expect_err("a wall share with no modeled zone must fail init");
        assert!(
            err.to_string().contains("wall_heat_fraction"),
            "the error must name the field, got: {err}"
        );
    }

    /// The evaporator draw, fan heat and standing loss of a heat pump water
    /// heater in a location with no modeled zone stay in that location,
    /// never in a modeled zone.
    #[test]
    fn ambient_placed_hpwh_contributes_nothing_to_any_zone() {
        let cfg = placed_config(None, "other non-freezing space");
        let mut e = env(24.0);
        e.ambient_other_space_c.other_non_freezing_space = Some(hares_types::AmbientAirTemps {
            dry_bulb_c: 24.0,
            wet_bulb_c: 16.0,
        });
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        let mut p = ports();
        for _ in 0..10 {
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        }
        assert!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(0.0) > 0.0);
        let zone = &p.thermal[0];
        assert_eq!(
            (
                zone.sensible_gain_w,
                zone.radiant_gain_w,
                zone.latent_gain_w
            ),
            (0.0, 0.0, 0.0),
            "an ambient-placed HPWH must not add or remove heat in zone 1"
        );
        assert!(
            eq.ports()
                .iter()
                .all(|port| port.port_type != hares_types::PortType::Thermal),
            "an ambient-placed HPWH declares no thermal port"
        );
    }

    #[test]
    fn hpwh_cop_clamped_to_physical_range() {
        // HPWH with pathological COP curve (c0=100) and rated COP=100
        // produces unbounded per-step COP ~100. Verify telemetry COP is
        // clamped to [0.0, 8.0].
        let typed = HeatPumpWaterHeaterConfig {
            cop: Some(100.0),
            cop_biquadratic_coeffs: Some([100.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ..base_typed_config()
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        // Zone at 24°C (well above default COP curve ref), tank at 40°C.
        eq.init(&cfg, &env(24.0)).unwrap();
        let mut ports = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut ports)
            .unwrap();

        let cop = eq.telemetry().get(tk::COP).unwrap_or(-1.0);
        assert!(
            cop.is_finite() && (0.0..=8.0).contains(&cop),
            "HPWH COP must be in [0.0, 8.0], got {cop}"
        );
        // Unclamped COP would be ~100; clamping must have reduced it.
        assert!(
            cop < 50.0,
            "COP must have been clamped below 50 (raw ~100), got {cop}"
        );
    }

    /// A 12-node stratified HPWH fixture whose condenser sees a hot tank, the
    /// reachable nonpositive-COP state: nodes `0..n-1` at `top_c`, the bottom
    /// node at `bottom_c`.
    fn stratified_hpwh(
        env: &EnvironmentState,
        typed: HeatPumpWaterHeaterConfig,
        top_c: f64,
        bottom_c: f64,
    ) -> HeatPumpWH {
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, env).unwrap();
        let n_nodes = eq.tank.n_nodes();
        for (node, temp) in eq.tank.node_temps_mut().iter_mut().enumerate() {
            *temp = if node + 1 < n_nodes { top_c } else { bottom_c };
        }
        eq
    }

    /// The shared stratified 12-node high-tank config: setpoint 85 C, backup
    /// threshold 72 C, and a 100 C high limit, so the hot condenser band sits
    /// above the backup threshold and the compressor would otherwise run.
    fn stratified_config(
        backup_element_power_w: f64,
        control_mode: Option<&str>,
    ) -> HeatPumpWaterHeaterConfig {
        HeatPumpWaterHeaterConfig {
            tank_nodes: Some(12),
            setpoint_c: Some(85.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(100.0),
            backup_enable_offset_c: Some(13.0),
            compressor_power_w: Some(1200.0),
            cop: Some(3.45),
            fan_power_w: Some(35.0),
            parasitic_power_w: Some(1.0),
            backup_element_power_w: Some(backup_element_power_w),
            element_hp_control_mode: control_mode.map(str::to_string),
            low_power_hpwh: Some(true),
            uniform_energy_factor: Some(5.0),
            ..base_typed_config()
        }
    }

    /// A zero-output COP curve locks the compressor out and hands off to the
    /// installed backup element: zero compressor draw, zero delivered
    /// heat-pump heat, zero zone extraction, and the element carries the call
    /// for heat with no synthetic compressor draw.
    #[test]
    fn hpwh_cop_zero_curve_prevents_nan_in_energy_balance() {
        let typed = HeatPumpWaterHeaterConfig {
            cop_biquadratic_coeffs: Some([0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            cop: Some(3.45),
            ..base_typed_config()
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        // Tank starts at 40 C (from base_typed_config) with setpoint 52 C:
        // the call for heat is active.
        eq.init(&cfg, &env(24.0)).unwrap();
        let mut ports = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::COP).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_KW).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        // The installed backup element takes over cleanly: the fan is off, so
        // the total draw is the element plus the 1 W standby parasitic.
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), 4501.0);
    }

    /// A backup-less unit with a zero-output COP curve draws only its standby
    /// parasitic with the evaporator fan off, and no phantom heat reaches the
    /// tank.
    #[test]
    fn hpwh_cop_zero_curve_backup_less_draws_only_standby() {
        let typed = HeatPumpWaterHeaterConfig {
            cop_biquadratic_coeffs: Some([0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            cop: Some(3.45),
            backup_element_power_w: Some(0.0),
            ..base_typed_config()
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();
        let before = weighted_average_tank_temp(eq.tank.node_temps(), eq.tank.node_volumes_m3());
        let mut ports = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 0.0);
        // Only the standby parasitic, with the 35 W fan off.
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), 1.0);
        let after = weighted_average_tank_temp(eq.tank.node_temps(), eq.tank.node_volumes_m3());
        assert!(
            after <= before,
            "a locked-out backup-less HPWH must not heat the tank: {after} > {before}"
        );
    }

    /// A stratified 12-node low-power tank whose condenser band drives the
    /// low-power COP curve negative: the compressor is locked out in every
    /// backup configuration, the fan stops, and an installed element carries
    /// the call for heat.
    #[test]
    fn stratified_low_power_nonpositive_cop_locks_out_the_compressor() {
        let env = env_with_wet_bulb(62.77, 62.77);

        // Backup-less: standby parasitics only.
        let mut eq = stratified_hpwh(&env, stratified_config(0.0, None), 92.0, 40.0);
        let cond = eq.condenser_temp_c();
        assert!(
            eq.active_cop_at(62.77, cond) < 0.0,
            "fixture must drive the low-power COP negative, got {}",
            eq.active_cop_at(62.77, cond)
        );
        assert!(
            eq.active_capacity_at(62.77, cond) > 0.0,
            "fixture must keep the capacity positive"
        );
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), 1.0);
        assert!(
            p.thermal[0].sensible_gain_w.abs() < 100.0,
            "only standby parasitic and tank jacket loss may reach the zone, got {} W",
            p.thermal[0].sensible_gain_w
        );
        assert_eq!(
            p.thermal[0].latent_gain_w, 0.0,
            "locked-out compressor must emit zero latent gain"
        );

        // MutuallyExclusive with an installed element: clean handoff above the
        // backup threshold.
        let mut eq = stratified_hpwh(&env, stratified_config(4500.0, None), 92.0, 40.0);
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), 4501.0);

        // Simultaneous with an installed element: the compressor stays off.
        let mut eq = stratified_hpwh(
            &env,
            stratified_config(4500.0, Some("Simultaneous")),
            92.0,
            40.0,
        );
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);

        // hp_only_mode still permits the installed element during curve lockout.
        let mut hp_only = stratified_config(4500.0, None);
        hp_only.hp_only_mode = Some(true);
        let mut eq = stratified_hpwh(&env, hp_only, 92.0, 40.0);
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);
    }

    /// The widened `[0.0, 100.0]` C wet-bulb domain reaches hot low-power
    /// operation the old `(5.0, 45.0)` C clamp masked: a stratified tank whose
    /// condenser band drives the low-power COP negative under the widened
    /// domain locks the compressor out in every backup configuration, exactly
    /// like the bounds-independent `(5.0, 45.0)` C case above.
    #[test]
    fn widened_bounds_stratified_low_power_nonpositive_cop_locks_out_the_compressor() {
        let env = env_with_wet_bulb(62.77, 62.77);

        // Backup-less: standby parasitics only.
        let mut eq = stratified_hpwh(&env, stratified_config(0.0, None), 91.0, 40.0);
        let cond = eq.condenser_temp_c();
        assert!((cond - (105.0 * 91.0 + 5.0 * 40.0) / 110.0).abs() < 1e-9);
        assert!(
            (eq.active_cop_at(62.77, cond) + 0.146969).abs() < 1e-5,
            "fixture must drive the low-power COP negative under the widened domain, got {}",
            eq.active_cop_at(62.77, cond)
        );
        assert!(
            eq.active_capacity_at(62.77, cond) > 0.0,
            "fixture must keep the capacity positive"
        );
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), 1.0);

        // MutuallyExclusive with an installed element: clean handoff above the
        // backup threshold.
        let mut eq = stratified_hpwh(&env, stratified_config(4500.0, None), 91.0, 40.0);
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), 4501.0);

        // Simultaneous with an installed element: the compressor stays off.
        let mut eq = stratified_hpwh(
            &env,
            stratified_config(4500.0, Some("Simultaneous")),
            91.0,
            40.0,
        );
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);
    }

    /// A blended standard/low-power selection whose condenser band drives the
    /// blended COP negative is locked out identically to the pure low-power
    /// curve.
    #[test]
    fn blended_nonpositive_cop_locks_out_the_compressor() {
        let env = env_with_wet_bulb(62.77, 62.77);
        let mut typed = stratified_config(4500.0, None);
        typed.low_power_hpwh = None;
        typed.uniform_energy_factor = Some(4.9);
        let mut eq = stratified_hpwh(&env, typed, 98.0, 35.0);
        let cond = eq.condenser_temp_c();
        assert!(
            eq.active_cop_at(62.77, cond) < 0.0,
            "fixture must drive the blended COP negative, got {}",
            eq.active_cop_at(62.77, cond)
        );
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);
    }

    /// A zero-output capacity curve makes the compressor inoperable even when
    /// the COP is positive: the fan stops and the element takes over instead
    /// of spinning the evaporator for zero delivered heat.
    #[test]
    fn zero_capacity_curve_locks_out_the_compressor() {
        let typed = HeatPumpWaterHeaterConfig {
            capacity_biquadratic_coeffs: Some([0.0; 6]),
            ..base_typed_config()
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();
        let mut p = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut p)
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap(), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
            4500.0
        );
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE).unwrap(), 2.0);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), 4501.0);
    }

    /// A non-finite capacity curve locks the compressor out without publishing
    /// a non-finite telemetry value that would fail the dwelling's step.
    #[test]
    fn non_finite_capacity_curve_locks_out_without_non_finite_telemetry() {
        let typed = HeatPumpWaterHeaterConfig {
            // Finite coefficients overflow to +Inf at the evaluation point.
            capacity_biquadratic_coeffs: Some([f64::MAX, f64::MAX, 0.0, 0.0, 0.0, 0.0]),
            ..base_typed_config()
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();
        let mut p = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut p)
            .unwrap();

        assert!(!eq.compressor_on);
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W), Some(4500.0));
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE), Some(2.0));
        assert_eq!(eq.telemetry().get(tk::CAP_MULT), Some(0.0));
        assert_eq!(
            eq.telemetry().non_finite_latch(),
            None,
            "an inoperable capacity curve must not fail the run through telemetry"
        );
    }

    /// A heat-pump-only override cannot revive an inoperable compressor or
    /// enable backup, while the combined override hands off to its element.
    #[test]
    fn nonpositive_cop_mode_overrides_respect_backup_permission() {
        use hares_types::OperatingMode;

        let env = env_with_wet_bulb(62.77, 62.77);
        for (override_mode, expected_mode, backup_w, electric_w) in [
            (OperatingMode::HeatPumpWH, OperatingMode::Off, 0.0, 1.0),
            (
                OperatingMode::HeatingHPAndER,
                OperatingMode::BackupElement,
                4500.0,
                4501.0,
            ),
        ] {
            let mut eq = stratified_hpwh(&env, stratified_config(4500.0, None), 92.0, 40.0);
            eq.apply_signal(&hares_types::ControlSignal::ModeOverride {
                mode: override_mode,
            })
            .unwrap();
            assert_eq!(eq.update_control(&env), expected_mode);
            assert!(!eq.compressor_on);

            let mut p = ports();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
            assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap(), 0.0);
            assert_eq!(
                eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap(),
                backup_w
            );
            assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW).unwrap(), electric_w);
            assert_eq!(
                eq.telemetry().get(tk::OPERATING_MODE).unwrap(),
                match expected_mode {
                    OperatingMode::Off => 0.0,
                    OperatingMode::BackupElement => 2.0,
                    _ => unreachable!(),
                }
            );
        }
    }

    /// A running compressor whose curves turn nonpositive is released at once,
    /// bypassing `min_on_time_s`, and an installed element takes over.
    #[test]
    fn nonpositive_cop_releases_a_running_compressor_despite_min_on_time() {
        let env = env_with_wet_bulb(62.77, 62.77);
        let mut typed = stratified_config(4500.0, None);
        typed.min_on_time_s = Some(600.0);
        let mut eq = stratified_hpwh(&env, typed, 92.0, 40.0);
        eq.compressor_on = true;
        eq.compressor_on_since_s = Some(10.0);

        let mode = eq.update_control(&env);
        assert!(
            !eq.compressor_on,
            "a nonpositive COP must release the compressor immediately"
        );
        assert!(eq.backup_on, "an installed backup must take over");
        assert_eq!(mode, hares_types::OperatingMode::BackupElement);
    }

    #[derive(Default)]
    struct RecordedWarn {
        equipment: Option<String>,
        reason: Option<String>,
        wet_bulb_c: Option<f64>,
        condenser_temp_c: Option<f64>,
        cop_raw: Option<f64>,
        cap_raw: Option<f64>,
        cap_mult: Option<f64>,
    }

    impl tracing::field::Visit for RecordedWarn {
        fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
            match field.name() {
                "wet_bulb_c" => self.wet_bulb_c = Some(value),
                "condenser_temp_c" => self.condenser_temp_c = Some(value),
                "cop_raw" => self.cop_raw = Some(value),
                "cap_raw" => self.cap_raw = Some(value),
                "cap_mult" => self.cap_mult = Some(value),
                _ => {}
            }
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            match field.name() {
                "equipment" => self.equipment = Some(value.to_string()),
                "reason" => self.reason = Some(value.to_string()),
                _ => {}
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            match field.name() {
                "equipment" => self.equipment = Some(format!("{value:?}")),
                "reason" => self.reason = Some(format!("{value:?}")),
                _ => {}
            }
        }
    }

    fn capture_warnings(f: impl FnOnce()) -> Vec<RecordedWarn> {
        use std::sync::{Arc, Mutex};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        struct WarnCapture(Arc<Mutex<Vec<RecordedWarn>>>);

        impl Subscriber for WarnCapture {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                *metadata.level() == tracing::Level::WARN
            }

            fn new_span(&self, _attributes: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }

            fn record(&self, _span: &Id, _values: &Record<'_>) {}

            fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

            fn event(&self, event: &Event<'_>) {
                let mut entry = RecordedWarn::default();
                event.record(&mut entry);
                self.0.lock().expect("warn capture lock").push(entry);
            }

            fn enter(&self, _span: &Id) {}

            fn exit(&self, _span: &Id) {}
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = WarnCapture(Arc::clone(&events));
        tracing::subscriber::with_default(subscriber, f);
        let guard = events.lock().expect("warn capture lock");
        guard
            .iter()
            .map(|e| RecordedWarn {
                equipment: e.equipment.clone(),
                reason: e.reason.clone(),
                wet_bulb_c: e.wet_bulb_c,
                condenser_temp_c: e.condenser_temp_c,
                cop_raw: e.cop_raw,
                cap_raw: e.cap_raw,
                cap_mult: e.cap_mult,
            })
            .collect()
    }

    /// Approaching the shipped low-power COP cutoff from the positive side
    /// (`0 < cop_raw < MIN_OPERABLE_COP`) locks out the compressor cleanly
    /// instead of diverging `capacity / cop_raw` into extreme electrical draw
    /// and phantom zone heat injection; normal operation (`T_tank <= 70 C`)
    /// stays unaffected.
    #[test]
    fn low_power_sub_unity_positive_cop_locks_out_before_power_singularity() {
        let env = env_with_wet_bulb(62.77, 62.77);

        // Positive-side approach (85.5, 86.0, 86.05 C -> 0 < cop_raw < 1.0)
        // and immediate negative crossing (86.10 C -> cop_raw < 0.0).
        for (target_cond_c, expect_positive_cop) in
            [(85.50, true), (86.00, true), (86.05, true), (86.10, false)]
        {
            let bottom_c = 40.0;
            let top_c = (110.0 * target_cond_c - 5.0 * bottom_c) / 105.0;

            // Backup-less: zero compressor draw, zero zone extraction/humidification.
            let mut eq = stratified_hpwh(&env, stratified_config(0.0, None), top_c, bottom_c);
            let cond = eq.condenser_temp_c();
            assert!((cond - target_cond_c).abs() < 1e-9);
            let cop_raw = eq.evaluate_cop_raw(62.77, cond);
            assert!(
                cop_raw < MIN_OPERABLE_COP,
                "condenser {target_cond_c} C must sit below MIN_OPERABLE_COP, got {cop_raw}"
            );
            if expect_positive_cop {
                assert!(
                    cop_raw > 0.0,
                    "condenser {target_cond_c} C must approach cutoff from positive side, got {cop_raw}"
                );
            } else {
                assert!(
                    cop_raw < 0.0,
                    "condenser {target_cond_c} C must cross below zero, got {cop_raw}"
                );
            }
            let mut p = ports();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
            assert!(!eq.compressor_on);
            assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));
            assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W), Some(0.0));
            assert_eq!(eq.telemetry().get(tk::OPERATING_MODE), Some(0.0));
            assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(1.0));
            assert!(
                p.thermal[0].sensible_gain_w.abs() < 100.0,
                "locked-out backup-less unit at {target_cond_c} C must emit only parasitic + jacket loss, got {} W",
                p.thermal[0].sensible_gain_w
            );
            assert_eq!(p.thermal[0].latent_gain_w, 0.0);

            // Backup installed: clean handoff to backup resistance element.
            let mut eq = stratified_hpwh(&env, stratified_config(4500.0, None), top_c, bottom_c);
            let mut p = ports();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
            assert!(!eq.compressor_on);
            assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));
            assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W), Some(0.0));
            assert_eq!(eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W), Some(4500.0));
            assert_eq!(eq.telemetry().get(tk::OPERATING_MODE), Some(2.0));
            assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(4501.0));
            assert_eq!(p.thermal[0].latent_gain_w, 0.0);
        }

        // Normal operating point (T_tank = 70 C, setpoint = 75 C) stays well
        // above MIN_OPERABLE_COP and runs the compressor normally.
        let mut normal_cfg = stratified_config(4500.0, None);
        normal_cfg.setpoint_c = Some(75.0);
        let mut normal_eq = stratified_hpwh(&env, normal_cfg, 70.0, 70.0);
        assert!(normal_eq.evaluate_cop_raw(62.77, 70.0) > MIN_OPERABLE_COP);
        let mut p = ports();
        normal_eq
            .step(&env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert!(normal_eq.compressor_on);
        assert_eq!(normal_eq.telemetry().get(tk::OPERATING_MODE), Some(1.0));
        assert!(normal_eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap() > 0.0);
        assert!(
            normal_eq
                .telemetry()
                .get(tk::ZONE_HEAT_EXTRACTION_W)
                .unwrap()
                > 0.0
        );
    }

    /// The curve-lockout warning fires once per run, carrying the reason and
    /// curve inputs/outputs, even across consecutive inoperable steps.
    /// Reinitializing the equipment starts a fresh warning lifecycle.
    #[test]
    fn nonpositive_cop_warns_once_per_run_and_again_after_reinitialization() {
        let env = env_with_wet_bulb(62.77, 62.77);
        let typed = stratified_config(4500.0, None);
        let cfg = equipment_config(typed.clone());
        let mut eq = stratified_hpwh(&env, typed, 92.0, 40.0);
        let recorded = capture_warnings(|| {
            let mut p = ports();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();

            eq.init(&cfg, &env).unwrap();
            let n_nodes = eq.tank.n_nodes();
            for (node, temp) in eq.tank.node_temps_mut().iter_mut().enumerate() {
                *temp = if node + 1 < n_nodes { 92.0 } else { 40.0 };
            }
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        });

        assert_eq!(
            recorded.len(),
            2,
            "consecutive steps share one warning, and reinitialization resets it"
        );
        assert_eq!(recorded[0].equipment.as_deref(), Some("HPWH"));
        assert_eq!(recorded[0].reason.as_deref(), Some("cop_below_minimum"));
        assert!(
            recorded[0]
                .cop_raw
                .is_some_and(|cop| cop.is_finite() && cop < MIN_OPERABLE_COP),
            "the warning must carry the inoperable raw COP"
        );
        assert!(recorded[0].wet_bulb_c.is_some());
        assert!(recorded[0].condenser_temp_c.is_some());
        assert!(recorded[0].cap_raw.is_some());
        assert!(recorded[0].cap_mult.is_some());
        assert_eq!(recorded[1].reason.as_deref(), Some("cop_below_minimum"));
        assert!(
            recorded[1]
                .cop_raw
                .is_some_and(|cop| cop.is_finite() && cop < MIN_OPERABLE_COP),
            "the first step after reinitialization must warn again"
        );
    }

    /// Zero/nonpositive and non-finite capacity curve lockouts emit structured
    /// diagnostics naming the capacity reason and raw curve outputs.
    #[test]
    fn capacity_curve_lockouts_emit_structured_warning() {
        // Shipped standard curve at setpoint 85 C, dry bulb 8 C (inside
        // [7.22, 43.33] C ambient bounds), wet bulb 0 C, tank at 83 C: COP
        // stays above 1.0 (~1.185) while capacity hits 0.0.
        let std_env = env_with_wet_bulb(8.0, 0.0);
        let std_typed = HeatPumpWaterHeaterConfig {
            cop: Some(DEFAULT_RATED_COP),
            setpoint_c: Some(85.0),
            deadband_c: Some(1.5),
            max_tank_temp_c: Some(100.0),
            initial_tank_temp_c: Some(83.0),
            backup_enable_offset_c: Some(13.0),
            ..base_typed_config()
        };
        let std_cfg = equipment_config(std_typed);
        let mut std_eq = HeatPumpWH::new(std_cfg.clone());
        std_eq.init(&std_cfg, &std_env).unwrap();
        let resolved_wb = std_eq
            .siting
            .inlet_air_cached(&std_env, "HPWH", &mut None)
            .unwrap()
            .wet_bulb_c;
        assert!(
            resolved_wb.abs() < 1e-4,
            "expected ~0 C wet bulb, got {resolved_wb}"
        );
        assert!(std_eq.evaluate_cop_raw(resolved_wb, 83.0) >= MIN_OPERABLE_COP);
        assert_eq!(std_eq.active_capacity_at(resolved_wb, 83.0), 0.0);

        let std_warns = capture_warnings(|| {
            let mut p = ports();
            std_eq
                .step(&std_env, Duration::from_secs(60), &mut p)
                .unwrap();
            std_eq
                .step(&std_env, Duration::from_secs(60), &mut p)
                .unwrap();
        });
        assert_eq!(std_warns.len(), 1);
        assert_eq!(std_warns[0].equipment.as_deref(), Some("HPWH"));
        assert_eq!(std_warns[0].reason.as_deref(), Some("nonpositive_capacity"));
        assert_eq!(std_warns[0].cap_raw, Some(0.0));
        assert_eq!(std_warns[0].cap_mult, Some(0.0));
        assert!(
            std_warns[0]
                .cop_raw
                .is_some_and(|cop| cop.is_finite() && cop >= MIN_OPERABLE_COP)
        );
        assert_eq!(std_eq.telemetry().get(tk::OPERATING_MODE), Some(2.0));
        assert_eq!(std_eq.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));

        // Non-finite capacity curve emits `non_finite_capacity` with cap_mult 0.
        let inf_typed = HeatPumpWaterHeaterConfig {
            capacity_biquadratic_coeffs: Some([f64::MAX, f64::MAX, 0.0, 0.0, 0.0, 0.0]),
            ..base_typed_config()
        };
        let inf_cfg = equipment_config(inf_typed);
        let mut inf_eq = HeatPumpWH::new(inf_cfg.clone());
        inf_eq.init(&inf_cfg, &env(24.0)).unwrap();
        let inf_warns = capture_warnings(|| {
            let mut p = ports();
            inf_eq
                .step(&env(24.0), Duration::from_secs(60), &mut p)
                .unwrap();
        });
        assert_eq!(inf_warns.len(), 1);
        assert_eq!(inf_warns[0].reason.as_deref(), Some("non_finite_capacity"));
        assert!(inf_warns[0].cap_raw.is_some_and(|v| !v.is_finite()));
        assert_eq!(inf_warns[0].cap_mult, Some(0.0));
    }

    /// Idle, ambient-locked, and backup-override steps with inoperable curves
    /// neither emit a curve-lockout warning nor consume the one-shot latch, so
    /// the first genuine curve-driven lockout still warns.
    #[test]
    fn idle_and_ambient_locked_steps_do_not_warn_or_consume_curve_lockout_latch() {
        let valid_env = env_with_wet_bulb(62.77, 62.77);
        let out_of_range_env = env_with_wet_bulb(70.0, 62.77);
        let mut eq = stratified_hpwh(&valid_env, stratified_config(4500.0, None), 92.0, 40.0);

        // 1. Idle step (all nodes at 92 C, above 85 C setpoint, below 100 C limit).
        eq.tank.node_temps_mut().fill(92.0);
        let idle_warns = capture_warnings(|| {
            let mut p = ports();
            eq.step(&valid_env, Duration::from_secs(60), &mut p)
                .unwrap();
        });
        assert!(
            idle_warns.is_empty(),
            "idle step must not emit a curve-lockout warning"
        );

        // Restore active call-for-heat stratification (control_temp = 79 C < 83 C).
        let n_nodes = eq.tank.n_nodes();
        for (node, temp) in eq.tank.node_temps_mut().iter_mut().enumerate() {
            *temp = if node + 1 < n_nodes { 92.0 } else { 40.0 };
        }

        // 2. Ambient-locked step (dry bulb 70 C > 62.78 C max ambient).
        let ambient_warns = capture_warnings(|| {
            let mut p = ports();
            eq.step(&out_of_range_env, Duration::from_secs(60), &mut p)
                .unwrap();
        });
        assert!(
            ambient_warns.is_empty(),
            "ambient-locked step must not emit a curve-lockout warning"
        );

        // 3. Explicit BackupElement mode override in valid ambient.
        eq.apply_signal(&hares_types::ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::BackupElement,
        })
        .unwrap();
        let override_warns = capture_warnings(|| {
            let mut p = ports();
            eq.step(&valid_env, Duration::from_secs(60), &mut p)
                .unwrap();
        });
        assert!(
            override_warns.is_empty(),
            "backup-only mode override must not emit a curve-lockout warning"
        );

        // 4. Release override and clear latched backup: genuine active curve
        //    lockout now fires the warning for the first time.
        eq.apply_signal(&hares_types::ControlSignal::ModeOverrideRelease)
            .unwrap();
        eq.backup_on = false;
        let lockout_warns = capture_warnings(|| {
            let mut p = ports();
            eq.step(&valid_env, Duration::from_secs(60), &mut p)
                .unwrap();
        });
        assert_eq!(
            lockout_warns.len(),
            1,
            "the first genuine curve-driven lockout must still warn after non-lockout steps"
        );
        assert_eq!(
            lockout_warns[0].reason.as_deref(),
            Some("cop_below_minimum")
        );
    }

    /// Restoring a checkpoint in-process resets the one-shot curve-lockout
    /// warning latch so diagnostic behavior matches a fresh-process restore.
    #[test]
    fn curve_lockout_warning_latch_resets_on_load_state() {
        let env = env_with_wet_bulb(62.77, 62.77);
        let mut eq = stratified_hpwh(&env, stratified_config(4500.0, None), 92.0, 40.0);
        let checkpoint = eq.save_state().unwrap();

        let recorded = capture_warnings(|| {
            let mut p = ports();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();

            eq.load_state(&checkpoint).unwrap();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        });

        assert_eq!(
            recorded.len(),
            2,
            "load_state must reset the curve-lockout warning latch"
        );
        assert_eq!(recorded[0].reason.as_deref(), Some("cop_below_minimum"));
        assert_eq!(recorded[1].reason.as_deref(), Some("cop_below_minimum"));
    }

    /// An infinite (`+Inf`) COP curve output locks the compressor out, zeroes
    /// compressor draw and zone extraction, publishes `0.0` (not `8.0`) COP
    /// telemetry without tripping the non-finite telemetry latch, and emits a
    /// `non_finite_cop` structured warning.
    #[test]
    fn infinite_cop_curve_output_locks_out_reports_zero_cop_and_warns() {
        // Backup-installed: clean handoff to backup element.
        let typed = HeatPumpWaterHeaterConfig {
            cop_biquadratic_coeffs: Some([f64::MAX, f64::MAX, 0.0, 0.0, 0.0, 0.0]),
            cop: Some(3.45),
            ..base_typed_config()
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();

        let warns = capture_warnings(|| {
            let mut p = ports();
            eq.step(&env(24.0), Duration::from_secs(60), &mut p)
                .unwrap();
        });
        assert!(!eq.compressor_on);
        assert_eq!(eq.telemetry().get(tk::COP), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W), Some(4500.0));
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE), Some(2.0));
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(4501.0));
        assert_eq!(eq.telemetry().non_finite_latch(), None);
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].reason.as_deref(), Some("non_finite_cop"));
        assert!(warns[0].cop_raw.is_some_and(f64::is_infinite));

        // Backup-less: standby parasitic only, no tank heating.
        let bl_typed = HeatPumpWaterHeaterConfig {
            cop_biquadratic_coeffs: Some([f64::MAX, f64::MAX, 0.0, 0.0, 0.0, 0.0]),
            cop: Some(3.45),
            backup_element_power_w: Some(0.0),
            ..base_typed_config()
        };
        let bl_cfg = equipment_config(bl_typed);
        let mut bl_eq = HeatPumpWH::new(bl_cfg.clone());
        bl_eq.init(&bl_cfg, &env(24.0)).unwrap();
        let before =
            weighted_average_tank_temp(bl_eq.tank.node_temps(), bl_eq.tank.node_volumes_m3());
        let mut p = ports();
        bl_eq
            .step(&env(24.0), Duration::from_secs(60), &mut p)
            .unwrap();
        assert!(!bl_eq.compressor_on);
        assert_eq!(bl_eq.telemetry().get(tk::COP), Some(0.0));
        assert_eq!(bl_eq.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));
        assert_eq!(bl_eq.telemetry().get(tk::OPERATING_MODE), Some(0.0));
        assert_eq!(bl_eq.telemetry().get(tk::ELECTRIC_KW), Some(1.0));
        let after =
            weighted_average_tank_temp(bl_eq.tank.node_temps(), bl_eq.tank.node_volumes_m3());
        assert!(after <= before);
    }

    /// A NaN COP curve output is a typed invariant violation, never a silent
    /// compressor lockout. Finite coefficients that overflow to `Inf - Inf`
    /// at the evaluation point produce the NaN the config validation cannot
    /// carry directly.
    #[test]
    fn nan_cop_curve_output_is_an_invariant_violation() {
        for dt in [Duration::from_secs(60), Duration::from_secs(3600)] {
            let typed = HeatPumpWaterHeaterConfig {
                cop_biquadratic_coeffs: Some([0.0, f64::MAX, -f64::MAX, 0.0, 0.0, 0.0]),
                ..base_typed_config()
            };
            let cfg = equipment_config(typed);
            let e = env(24.0);
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &e).unwrap();
            let tank_before: Vec<u64> = eq.tank.node_temps().iter().map(|t| t.to_bits()).collect();
            let mut p = ports();
            let err = eq
                .step(&e, dt, &mut p)
                .expect_err("a NaN COP curve output must fail the step");
            assert!(
                matches!(
                    &err,
                    hares_types::HaresError::InvariantViolation { check_name, .. }
                        if check_name == "hpwh_cop_finite"
                ),
                "expected hpwh_cop_finite InvariantViolation at {dt:?}, got {err:?}"
            );
            assert_eq!(
                eq.tank
                    .node_temps()
                    .iter()
                    .map(|t| t.to_bits())
                    .collect::<Vec<_>>(),
                tank_before,
                "the invalid curve must be rejected before tank mutation at {dt:?}"
            );
            assert!(
                eq.inlet_cache.is_none(),
                "the transient inlet cache must be empty after the error at {dt:?}"
            );
        }
    }

    /// The `prepare_control -> update_control -> step` call sequence on
    /// `HeatPumpWH` resolves the evaporator wet-bulb once per timestep: no
    /// solve in `prepare_control`, no solve in an idle control pass, one solve
    /// total on an idle step, and one solve in the active control pass reused
    /// by the step. A changed psychrometric input between the control pass and
    /// the step invalidates the transient cache.
    #[test]
    fn prepare_update_step_sequence_resolves_the_evaporator_wet_bulb_once_per_timestep() {
        use crate::water_heater::siting::inlet_solve_count;

        let cfg = config();

        // Idle: the tank sits above the setpoint, so no pass calls for heat.
        let idle_env = env(24.0);
        let mut idle = HeatPumpWH::new(cfg.clone());
        idle.init(&cfg, &idle_env).unwrap();
        idle.tank.node_temps_mut().fill(60.0);

        inlet_solve_count::reset();
        idle.prepare_control(&idle_env);
        assert_eq!(
            inlet_solve_count::get(),
            0,
            "prepare_control must not solve the wet-bulb"
        );
        assert!(
            !idle.compressor_on,
            "prepare_control must not commit control"
        );

        inlet_solve_count::reset();
        idle.update_control(&idle_env);
        assert_eq!(
            inlet_solve_count::get(),
            0,
            "an idle control pass must not solve the wet-bulb"
        );

        // The idle step still resolves the inlet once and evaluates the curves.
        let pre_cond = idle.condenser_temp_c();
        let pre_inlet = idle
            .siting
            .inlet_air_cached(&idle_env, "HPWH", &mut None)
            .unwrap();
        let expected_cop =
            (idle.active_cop_at(pre_inlet.wet_bulb_c, pre_cond) * idle.cop_scale).clamp(0.0, 8.0);
        let expected_cap = idle
            .active_capacity_at(pre_inlet.wet_bulb_c, pre_cond)
            .max(0.0);
        inlet_solve_count::reset();
        let mut p = ports();
        idle.step(&idle_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(
            inlet_solve_count::get(),
            1,
            "an idle step must resolve the wet-bulb exactly once"
        );
        assert_eq!(idle.telemetry().get(tk::COP).unwrap(), expected_cop);
        assert_eq!(idle.telemetry().get(tk::CAP_MULT).unwrap(), expected_cap);

        // Active: the tank sits below the setpoint.
        let active_env = env(24.0);
        let mut active = HeatPumpWH::new(cfg.clone());
        active.init(&cfg, &active_env).unwrap();

        // Two active timesteps prove both the active no-op preparation and
        // that each step clears the cache for the next timestep.
        for _ in 0..2 {
            let control_before = (active.compressor_on, active.backup_on);
            inlet_solve_count::reset();
            active.prepare_control(&active_env);
            assert_eq!(inlet_solve_count::get(), 0);
            assert_eq!(
                (active.compressor_on, active.backup_on),
                control_before,
                "active prepare_control must not commit control"
            );

            inlet_solve_count::reset();
            assert_eq!(
                active.update_control(&active_env),
                hares_types::OperatingMode::HeatPumpWH
            );
            assert_eq!(
                inlet_solve_count::get(),
                1,
                "an active control pass must solve the wet-bulb exactly once"
            );

            inlet_solve_count::reset();
            active
                .step(&active_env, Duration::from_secs(60), &mut p)
                .unwrap();
            assert_eq!(
                inlet_solve_count::get(),
                0,
                "an active step must reuse the control pass's inlet"
            );
        }

        // A standalone step resolves the inlet once with no prior control pass.
        let mut standalone = HeatPumpWH::new(cfg.clone());
        standalone.init(&cfg, &active_env).unwrap();
        inlet_solve_count::reset();
        standalone
            .step(&active_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(
            inlet_solve_count::get(),
            1,
            "a standalone step must resolve the wet-bulb exactly once"
        );

        // Restoring state discards an inlet cached by the pre-restore control
        // pass, so the next step solves from its own environment.
        let mut restored = HeatPumpWH::new(cfg.clone());
        restored.init(&cfg, &active_env).unwrap();
        let checkpoint = restored.save_state().unwrap();
        restored.update_control(&active_env);
        restored.load_state(&checkpoint).unwrap();
        inlet_solve_count::reset();
        restored
            .step(&active_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(
            inlet_solve_count::get(),
            1,
            "load_state must discard the pre-restore inlet cache"
        );

        // Reinitialization likewise starts a fresh timestep: an inlet cached
        // by the old configuration's control pass must not suppress the solve.
        let mut reinitialized = HeatPumpWH::new(cfg.clone());
        reinitialized.init(&cfg, &active_env).unwrap();
        reinitialized.update_control(&active_env);
        reinitialized.init(&cfg, &active_env).unwrap();
        inlet_solve_count::reset();
        reinitialized
            .step(&active_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(
            inlet_solve_count::get(),
            1,
            "init must discard the previous configuration's inlet cache"
        );

        // A changed psychrometric input between the control pass and the step
        // invalidates the cache and forces a fresh solve.
        for changed in ["dry_bulb", "humidity_ratio", "pressure"] {
            let mut eq = HeatPumpWH::new(cfg.clone());
            let mut e = env(24.0);
            eq.init(&cfg, &e).unwrap();
            eq.update_control(&e);
            match changed {
                "dry_bulb" => e.zones[0].temperature_c += 0.5,
                "humidity_ratio" => e.zones[0].humidity_ratio += 1e-4,
                "pressure" => e.weather.pressure_kpa += 0.1,
                _ => unreachable!(),
            }
            inlet_solve_count::reset();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
            assert_eq!(
                inlet_solve_count::get(),
                1,
                "a changed {changed} must invalidate the cached inlet"
            );
        }
    }

    /// For a 12-node tank, condenser heat must be spread across multiple nodes
    /// rather than concentrated at a single node.
    #[test]
    fn condenser_heat_distributed_across_multiple_nodes_for_12_node_tank() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(40.0);
        typed.tank_nodes = Some(12);
        let cfg = equipment_config(typed);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();

        // Snapshot temperatures before step.
        let temps_before: Vec<f64> = eq.tank.node_temps().to_vec();

        let mut p = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let temps_after = eq.tank.node_temps();
        // Count how many nodes increased in temperature due to condenser heat.
        let nodes_heated = temps_before
            .iter()
            .zip(temps_after.iter())
            .filter(|(before, after)| *after > *before)
            .count();

        // The OCHRE 12-node distribution has non-zero weights for 7 nodes (indices 5-11).
        // After inversion mixing, at least 2 nodes must have been directly heated.
        assert!(
            nodes_heated >= 2,
            "Expected condenser heat distributed to multiple nodes, \
             but only {nodes_heated} nodes increased"
        );
    }

    /// When ambient temperature is below the lockout threshold (7.2°C), the
    /// compressor must be inhibited and mode must be BackupElement (if call for heat).
    #[test]
    fn ambient_lockout_below_minimum_forces_backup_element_mode() {
        let cold_env = env_with_wet_bulb(5.0, 4.0); // 5°C DB, well below 7.2°C lockout

        let mut eq = HeatPumpWH::new(config());
        eq.init(&config(), &cold_env).unwrap();
        // Tank starts at 40°C with setpoint 52°C → call for heat is active.

        let mode = eq.update_control(&cold_env);

        assert!(
            !eq.compressor_on,
            "Compressor must be off when ambient is below lockout"
        );
        // Backup should be on because there is a call for heat and ambient lockout forces ER.
        assert_eq!(
            mode,
            hares_types::OperatingMode::BackupElement,
            "Expected BackupElement mode during ambient lockout, got {mode:?}"
        );
    }

    /// When the tank's upper node exceeds max_tank_temp_c, the equipment must
    /// force Off regardless of call for heat or mode override.
    #[test]
    fn max_tank_temp_safety_forces_off_when_exceeded() {
        let mut typed = base_typed_config();
        typed.max_tank_temp_c = Some(60.0);
        let cfg = equipment_config(typed);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();

        // Manually set the tank temperature above the max to trigger the safety cutout.
        eq.tank.node_temps_mut().fill(65.0);

        let mode = eq.update_control(&env(24.0));
        assert_eq!(
            mode,
            hares_types::OperatingMode::Off,
            "Expected Off when tank exceeds max_tank_temp_c"
        );
        assert!(!eq.compressor_on);
        assert!(!eq.backup_on);
    }

    /// A non-finite reading at any node trips the high-limit cutout even
    /// when the thermostat nodes and every other reading are below the limit.
    #[test]
    fn max_tank_temp_safety_trips_on_any_non_finite_node() {
        let mut typed = base_typed_config();
        typed.max_tank_temp_c = Some(60.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();
        eq.compressor_on = true;
        eq.tank.node_temps_mut()[2] = f64::NAN;

        assert_eq!(
            eq.update_control(&env(24.0)),
            hares_types::OperatingMode::Off,
            "a NaN beside numeric nodes must trip the high-limit cutout"
        );
        assert!(!eq.compressor_on && !eq.backup_on);
    }

    /// Composite thermostat (3/4 upper + 1/4 lower) shuts compressor off earlier
    /// than a single lower-node sensor when the upper portion of the tank is hot
    /// but the lower portion is still cold.
    #[test]
    fn composite_thermostat_shuts_off_sooner_than_single_node() {
        use std::time::Duration;

        // Build two HPWHs: one with composite (default), one where we force single-node
        // by making thermostat_upper_node == thermostat_node.
        let mut cfg_composite = base_typed_config();
        cfg_composite.min_on_time_s = Some(0.0);
        let cfg_composite = equipment_config(cfg_composite);

        let mut cfg_single = base_typed_config();
        cfg_single.min_on_time_s = Some(0.0);
        let cfg_single = equipment_config(cfg_single);

        let e = env(24.0);

        let mut eq_composite = HeatPumpWH::new(cfg_composite.clone());
        eq_composite.init(&cfg_composite, &e).unwrap();

        let mut eq_single = HeatPumpWH::new(cfg_single.clone());
        eq_single.init(&cfg_single, &e).unwrap();
        eq_single.thermostat_upper_node = eq_single.thermostat_node;

        // Set tank profile: upper nodes hot (above setpoint), lower nodes cold.
        // With composite: control_temp = 0.75 * hot_upper + 0.25 * cold_lower (> setpoint → off).
        // With single (lower only): reads cold_lower → still calling for heat.
        let setpoint = 52.0_f64;
        let hot = setpoint + 5.0; // 57°C, well above setpoint
        let cold = setpoint - 10.0; // 42°C, well below setpoint - deadband

        for tank in [&mut eq_composite.tank, &mut eq_single.tank] {
            let n = tank.n_nodes();
            // Heat the top half hot, leave bottom half cold.
            let half = n / 2;
            for node in 0..half {
                let delta = hot - tank.node_temps()[node];
                let mcp = 1000.0 * tank.node_volumes_m3()[node] * 4183.0;
                let energy = delta * mcp;
                tank.heat_node(node, energy, Duration::from_secs(1))
                    .unwrap();
            }
            // Force bottom nodes cold by directly setting temperatures.
            for node in half..n {
                let delta = cold - tank.node_temps()[node];
                let mcp = 1000.0 * tank.node_volumes_m3()[node] * 4183.0;
                let energy = delta * mcp;
                if energy.abs() > 0.0 {
                    tank.heat_node(node, energy, Duration::from_secs(1))
                        .unwrap();
                }
            }
        }

        let mode_composite = eq_composite.update_control(&e);
        let mode_single = eq_single.update_control(&e);

        // Composite reads mostly the hot upper node → should be Off (satisfied).
        // Single reads only the cold lower node → should still call for heat.
        assert_eq!(
            mode_composite,
            hares_types::OperatingMode::Off,
            "Composite thermostat should be Off with hot upper, cold lower: got {mode_composite:?}"
        );
        assert_ne!(
            mode_single,
            hares_types::OperatingMode::Off,
            "Single lower-node thermostat should still call for heat when lower node is cold: got {mode_single:?}"
        );
    }

    /// Fan power must appear in total electrical consumption when compressor runs,
    /// and parasitic power when compressor is off.
    /// OCHRE WaterHeater.py:662,671.
    #[test]
    fn fan_and_parasitic_appear_in_electrical() {
        let mut typed = base_typed_config();
        typed.fan_power_w = Some(35.0);
        typed.parasitic_power_w = Some(2.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();

        // Step with compressor running (tank at 40C, setpoint 52C).
        let mut p = ports();
        eq.step(&env(24.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let comp = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
        let backup = eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap();
        assert!(comp > 0.0, "compressor must be running for this test");
        let total_electric_w = p.electrical.net_active_w();
        let expected_with_fan = comp + backup + 35.0;
        assert!(
            (total_electric_w - expected_with_fan).abs() < 1e-6,
            "total electric ({total_electric_w} W) must include fan power ({expected_with_fan} W)"
        );
    }

    /// SHR decomposes zone heat extraction into sensible + latent components.
    /// OCHRE WaterHeater.py:672-674.
    #[test]
    fn shr_produces_latent_gain_when_humidity_gap_exists() {
        let mut typed = base_typed_config();
        typed.shr = Some(0.88);
        typed.lost_heat_fraction = Some(0.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env(24.0)).unwrap();

        // DB=24, WB=14 => gap=10 > 0.1, so SHR < 1 applies.
        let e = env_with_wet_bulb(24.0, 14.0);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let comp = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
        assert!(comp > 0.0, "compressor must be running for SHR test");
        // HP extracts heat from zone (COP > 1), so hp_waste < 0.
        // Latent = hp_waste * (1-SHR) * keep_frac < 0 (dehumidification).
        assert!(
            p.thermal[0].latent_gain_w < 0.0,
            "latent gain should be negative (dehumidification) when COP>1, got {}",
            p.thermal[0].latent_gain_w
        );
    }

    /// Min-on-time prevents compressor from shutting off before the timer expires,
    /// even when the tank has risen above setpoint.
    #[test]
    fn hpwh_min_on_time_prevents_early_shutdown() {
        let mut typed = base_typed_config();
        typed.min_on_time_s = Some(120.0);
        let cfg = equipment_config(typed);

        let e = env(24.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Tank starts at 40°C, setpoint 52°C → compressor turns on after first step.
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert!(
            eq.compressor_on,
            "compressor must be on after first step with cold tank"
        );
        // Timer is now Some(60.0) -- 60s elapsed, less than 120s min_on_time.

        // Force the tank above setpoint+deadband by raising the setpoint to a very low value,
        // simulating conditions where call_for_heat would return false.
        // Direct approach: lower the setpoint below the current tank temperature.
        let tank_avg = eq
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("tank_avg_temp_c telemetry present");
        eq.setpoint_c = tank_avg - 10.0; // setpoint now well below tank → no call for heat

        // update_control with no call_for_heat but timer < min_on_time → compressor stays on.
        let mode = eq.update_control(&e);
        assert!(
            eq.compressor_on,
            "compressor must stay on: min-on-time not yet elapsed (60s < 120s), mode={mode:?}"
        );

        // Advance timer past 120s: one more step adds another 60s → total ≥ 120s elapsed.
        let mut p2 = ports();
        eq.step(&e, Duration::from_secs(60), &mut p2).unwrap();
        // compressor_on_since_s is now Some(120.0); min_on_time is met.
        // update_control should now allow the compressor to shut off.
        let mode_after = eq.update_control(&e);
        assert!(
            !eq.compressor_on,
            "compressor must turn off after min-on-time (120s) has elapsed, mode={mode_after:?}"
        );
    }

    /// compressor_on_since_s increments each step while running, then resets to None when off.
    #[test]
    fn hpwh_min_on_time_timer_lifecycle() {
        let mut typed = base_typed_config();
        // Set min_on_time_s well above test duration so the compressor never self-stops.
        typed.min_on_time_s = Some(9999.0);
        let cfg = equipment_config(typed);

        let e = env(24.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Three 60-second steps with cold tank → compressor runs all three.
        for _ in 0..3 {
            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
            assert!(
                eq.compressor_on,
                "compressor must remain on during each step"
            );
        }

        let elapsed = eq
            .compressor_on_since_s
            .expect("compressor_on_since_s must be Some while running");
        assert!(
            (elapsed - 180.0).abs() < 1.0,
            "elapsed time should be ~180s after 3×60s steps, got {elapsed}"
        );

        // Turn off the compressor by dropping min_on_time_s to 0 and setting setpoint
        // well below the current tank temp so there is no call for heat.
        eq.min_on_time_s = 0.0;
        eq.setpoint_c = 0.0;
        // Call step: update_control (inside step) sets compressor_on=false, then the
        // timer management block in step clears compressor_on_since_s to None.
        let mut p_off = ports();
        eq.step(&e, Duration::from_secs(60), &mut p_off).unwrap();

        assert!(
            !eq.compressor_on,
            "compressor should be off after setpoint dropped below tank temp"
        );
        assert!(
            eq.compressor_on_since_s.is_none(),
            "compressor_on_since_s must reset to None when compressor turns off"
        );
    }

    /// Safety cutout (max_tank_temp_c exceeded) must override min-on-time and force
    /// the compressor off immediately regardless of how recently it started.
    #[test]
    fn hpwh_safety_override_bypasses_min_on_time() {
        let mut typed = base_typed_config();
        // Long min-on-time so normal logic would keep the compressor running.
        typed.min_on_time_s = Some(600.0);
        let cfg = equipment_config(typed);

        let e = env(24.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // One step to start the compressor.
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert!(
            eq.compressor_on,
            "compressor must be running before safety test"
        );
        // Timer is Some(60.0) -- well below 600s.
        assert!(
            eq.compressor_on_since_s.is_some_and(|t| t < 600.0),
            "timer must be below min_on_time_s"
        );

        // Trigger the safety cutout: set max_tank_temp below the current upper-node temp.
        // The upper-node defaults to index 0 after init (n_nodes=6, upper=0).
        let upper_temp = eq.tank.node_temps()[eq.thermostat_upper_node];
        eq.max_tank_temp_c = upper_temp - 1.0;

        // update_control must force Off immediately, ignoring min-on-time.
        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
            hares_types::OperatingMode::Off,
            "safety cutout must produce Off mode, got {mode:?}"
        );
        assert!(
            !eq.compressor_on,
            "compressor must be off after safety cutout despite min-on-time not elapsed"
        );
        assert!(!eq.backup_on, "backup must also be off after safety cutout");
    }

    /// Heat delivered to the tank is proportional to cap_mult from the capacity curve.
    /// A unit-constant capacity curve (cap_mult = 1.0 everywhere) must deliver more
    /// heat than a curve that returns cap_mult < 1.0 at the same conditions.
    #[test]
    fn hpwh_capacity_curve_modulates_heat_delivery() {
        let mut low_typed = base_typed_config();
        low_typed.capacity_biquadratic_coeffs = Some([0.8, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let cfg_low = equipment_config(low_typed);

        let mut unit_typed = base_typed_config();
        unit_typed.capacity_biquadratic_coeffs = Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let cfg_unit = equipment_config(unit_typed);

        let e = env(24.0);

        let mut eq_low = HeatPumpWH::new(cfg_low.clone());
        eq_low.init(&cfg_low, &e).unwrap();
        let mut p_low = ports();
        eq_low
            .step(&e, Duration::from_secs(60), &mut p_low)
            .unwrap();

        let mut eq_unit = HeatPumpWH::new(cfg_unit.clone());
        eq_unit.init(&cfg_unit, &e).unwrap();
        let mut p_unit = ports();
        eq_unit
            .step(&e, Duration::from_secs(60), &mut p_unit)
            .unwrap();

        let cap_low = eq_low
            .telemetry()
            .get(tk::CAP_MULT)
            .expect("cap_mult must be in telemetry");
        let cap_unit = eq_unit
            .telemetry()
            .get(tk::CAP_MULT)
            .expect("cap_mult must be in telemetry");

        assert!(
            (cap_low - 0.8).abs() < 1e-6,
            "low curve must produce cap_mult = 0.8, got {cap_low}"
        );
        assert!(
            (cap_unit - 1.0).abs() < 1e-6,
            "unit curve must produce cap_mult = 1.0, got {cap_unit}"
        );

        let comp_low = eq_low
            .telemetry()
            .get(tk::COMPRESSOR_POWER_W)
            .expect("compressor_power_w in telemetry");
        let comp_unit = eq_unit
            .telemetry()
            .get(tk::COMPRESSOR_POWER_W)
            .expect("compressor_power_w in telemetry");

        assert!(
            comp_low > 0.0 && comp_unit > 0.0,
            "both compressors must be running for this comparison"
        );
        // Electrical draw = (compressor_power_w * cap_mult / cop) * duty.
        // Since both share the same COP curve and conditions, comp_unit / comp_low ≈ 1.0 / 0.8.
        let ratio = comp_unit / comp_low;
        assert!(
            (ratio - 1.0 / 0.8).abs() < 0.05,
            "unit-curve draw should be ~1/0.8 × low-curve draw, ratio={ratio:.4}"
        );
    }

    /// lost_heat_fraction reduces zone gains proportionally.
    /// OCHRE WaterHeater.py:673: sensible *= (1 - lost_heat_fraction).
    #[test]
    fn lost_heat_fraction_reduces_zone_gains() {
        let e = env_with_wet_bulb(24.0, 14.0);

        let mut typed0 = base_typed_config();
        typed0.lost_heat_fraction = Some(0.0);
        let cfg0 = equipment_config(typed0);
        let mut eq0 = HeatPumpWH::new(cfg0.clone());
        eq0.init(&cfg0, &e).unwrap();
        let mut p0 = ports();
        eq0.step(&e, Duration::from_secs(60), &mut p0).unwrap();

        let mut typed50 = base_typed_config();
        typed50.lost_heat_fraction = Some(0.5);
        let cfg50 = equipment_config(typed50);
        let mut eq50 = HeatPumpWH::new(cfg50.clone());
        eq50.init(&cfg50, &e).unwrap();
        let mut p50 = ports();
        eq50.step(&e, Duration::from_secs(60), &mut p50).unwrap();

        let sens0 = p0.thermal[0].sensible_gain_w;
        let sens50 = p50.thermal[0].sensible_gain_w;
        assert!(
            sens0.abs() > 1e-6,
            "baseline sensible gain must be non-zero for this test"
        );
        let ratio = sens50 / sens0;
        assert!(
            (ratio - 0.5).abs() < 0.05,
            "lost_heat_fraction=0.5 should halve sensible gain: ratio={ratio:.3}"
        );
    }

    #[test]
    fn lost_heat_fraction_0_75_reduces_zone_gain_to_25_percent() {
        let e = env_with_wet_bulb(24.0, 14.0);

        let mut typed0 = base_typed_config();
        typed0.lost_heat_fraction = Some(0.0);
        let cfg0 = equipment_config(typed0);
        let mut eq0 = HeatPumpWH::new(cfg0.clone());
        eq0.init(&cfg0, &e).unwrap();
        let mut p0 = ports();
        eq0.step(&e, Duration::from_secs(60), &mut p0).unwrap();

        let mut typed75 = base_typed_config();
        typed75.lost_heat_fraction = Some(0.75);
        let cfg75 = equipment_config(typed75);
        let mut eq75 = HeatPumpWH::new(cfg75.clone());
        eq75.init(&cfg75, &e).unwrap();
        let mut p75 = ports();
        eq75.step(&e, Duration::from_secs(60), &mut p75).unwrap();

        let sens0 = p0.thermal[0].sensible_gain_w;
        let sens75 = p75.thermal[0].sensible_gain_w;
        assert!(
            sens0.abs() > 1e-6,
            "baseline sensible gain must be non-zero for this test"
        );
        let skin_loss_w = eq0.telemetry().get(tk::SKIN_LOSS_W).unwrap_or(0.0);
        let hp_waste0 = sens0 - skin_loss_w;
        let hp_waste75 = sens75 - skin_loss_w;
        assert!(
            hp_waste0.abs() > 1e-6,
            "HP waste component must be non-zero for this test"
        );
        let ratio = hp_waste75 / hp_waste0;
        assert!(
            (ratio - 0.25).abs() < 0.05,
            "lost_heat_fraction=0.75 should leave 25% of HP waste heat in zone: ratio={ratio:.3}"
        );
    }

    #[test]
    fn lost_heat_fraction_default_none_equals_zero() {
        let e = env_with_wet_bulb(24.0, 14.0);

        let mut typed_explicit = base_typed_config();
        typed_explicit.lost_heat_fraction = Some(0.0);
        let cfg_explicit = equipment_config(typed_explicit);
        let mut eq_explicit = HeatPumpWH::new(cfg_explicit.clone());
        eq_explicit.init(&cfg_explicit, &e).unwrap();
        let mut p_explicit = ports();
        eq_explicit
            .step(&e, Duration::from_secs(60), &mut p_explicit)
            .unwrap();

        let mut typed_default = base_typed_config();
        typed_default.lost_heat_fraction = None;
        let cfg_default = equipment_config(typed_default);
        let mut eq_default = HeatPumpWH::new(cfg_default.clone());
        eq_default.init(&cfg_default, &e).unwrap();
        let mut p_default = ports();
        eq_default
            .step(&e, Duration::from_secs(60), &mut p_default)
            .unwrap();

        let sens_explicit = p_explicit.thermal[0].sensible_gain_w;
        let sens_default = p_default.thermal[0].sensible_gain_w;
        assert!(
            (sens_explicit - sens_default).abs() < 1e-6,
            "omitting lost_heat_fraction must produce same result as lost_heat_fraction=0.0: \
             explicit={sens_explicit:.6}, default={sens_default:.6}"
        );
    }

    #[test]
    fn backup_efficiency_scales_backup_power_delivery() {
        // Force backup-only mode so the backup element fires on the first step.
        // With backup_efficiency=0.8, delivered heat = 0.8 * electrical input,
        // so the tank heats less per step than at efficiency=1.0.
        let make_cfg = |eff: f64| {
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(20.0);
            typed.backup_enable_offset_c = Some(8.0);
            typed.backup_efficiency = Some(eff);
            // Use Simultaneous mode so backup fires alongside compressor
            // when control temp is below backup threshold.
            typed.element_hp_control_mode = Some("Simultaneous".into());
            equipment_config(typed)
        };

        let e = env(24.0);

        let cfg_100 = make_cfg(1.0);
        let mut eq_100 = HeatPumpWH::new(cfg_100.clone());
        eq_100.init(&cfg_100, &e).unwrap();
        let mut p_100 = ports();
        eq_100
            .step(&e, Duration::from_secs(60), &mut p_100)
            .unwrap();
        let backup_100 = eq_100.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap();
        assert!(
            backup_100 > 0.0,
            "backup must fire for this test: got {backup_100}"
        );
        let tank_100 = eq_100.telemetry().get(tk::TANK_AVG_TEMP_C).unwrap();

        let cfg_80 = make_cfg(0.8);
        let mut eq_80 = HeatPumpWH::new(cfg_80.clone());
        eq_80.init(&cfg_80, &e).unwrap();
        let mut p_80 = ports();
        eq_80.step(&e, Duration::from_secs(60), &mut p_80).unwrap();
        let backup_80 = eq_80.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap();
        assert!(
            backup_80 > 0.0,
            "backup must fire for this test: got {backup_80}"
        );
        let tank_80 = eq_80.telemetry().get(tk::TANK_AVG_TEMP_C).unwrap();

        // Both draw the same backup electrical power, but the 80% efficient
        // unit delivers less heat to the tank.
        assert!(
            tank_80 < tank_100,
            "backup_efficiency=0.8 ({tank_80:.4} C) must deliver less heat than 1.0 ({tank_100:.4} C)"
        );

        // Electrical consumption should be the same (same backup element draw).
        let elec_100 = p_100.electrical.load_power_w;
        let elec_80 = p_80.electrical.load_power_w;
        assert!(
            (elec_100 - elec_80).abs() < 0.01,
            "electrical consumption should be the same: {elec_100:.4} vs {elec_80:.4}"
        );
    }

    /// Z2's witness: a backup-only moment's assembled response is the
    /// backup element's impedance share, P = V²/R: 0.25 at 0.5 pu, not
    /// the unit row's own multiplier (0.825 x 0.25 - 0.44 x 0.5 + 0.615 =
    /// 0.60125), which the parent's premise normalization published as the
    /// scale while weighting the composition 415.8 W against the true
    /// 1000 W. The compressor is locked out at the fixture's ambient and
    /// the fan/parasitic draws are zero, so the moment's composition is
    /// the backup element alone.
    #[test]
    fn backup_only_moment_reports_the_impedance_response_as_assembled() {
        let make_cfg = || {
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(20.0);
            typed.backup_enable_offset_c = Some(8.0);
            typed.fan_power_w = Some(0.0);
            typed.parasitic_power_w = Some(0.0);
            // Above every ambient the fixture can present: the compressor
            // cannot run, so the step is backup-only.
            typed.min_ambient_temp_c = Some(40.0);
            equipment_config(typed)
        };
        let run = |voltage_pu: f64| -> HeatPumpWH {
            let cfg = make_cfg();
            let mut env_run = env(24.0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &env_run).unwrap();
            let mut p = ports();
            eq.step(&env_run, Duration::from_secs(60), &mut p).unwrap();
            eq
        };
        let draw = |eq: &HeatPumpWH| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the unit must report its draw, got {other:?}"),
        };

        let nominal_unit = run(1.0);
        let nominal_w = draw(&nominal_unit);
        assert!(nominal_w > 0.0, "fixture: the backup element must fire");
        let compressor_ran = nominal_unit
            .telemetry()
            .get(tk::COMPRESSOR_POWER_W)
            .unwrap_or(0.0);
        assert!(
            compressor_ran == 0.0,
            "fixture: the moment must be backup-only, compressor drew {compressor_ran}"
        );

        let sag_unit = run(0.5);
        let sag_w = draw(&sag_unit);
        // P = V²/R: exactly a quarter of the nominal draw (x 0.25 is exact
        // in f64, and the pre-scaling draw is voltage-invariant).
        assert!(
            (sag_w - nominal_w * 0.25).abs() < 1e-9,
            "the backup element at 0.5 pu must draw exactly a quarter of \
             the nominal ({}, got {sag_w})",
            nominal_w * 0.25
        );

        // The reported nominal draw is the components' pre-scaling sum, so
        // the assembled response the premise aggregate answers is 0.25,
        // not the unit row's 0.60125.
        let reported_nominal = sag_unit
            .nominal_electric_draw_w()
            .expect("the stepped unit drew power");
        assert!(
            (reported_nominal - nominal_w).abs() < 1e-6 * nominal_w,
            "the reported nominal draw must be the components' pre-scaling \
             sum ({nominal_w}), got {reported_nominal}"
        );
        let response = sag_w / reported_nominal;
        assert!(
            (response - 0.25).abs() < 1e-9,
            "the assembled response must be the impedance share 0.25, got \
             {response}"
        );
    }

    // --- cop_curve_is_normalized tests ---

    /// When `cop_curve_is_normalized = false`, the COP should equal
    /// `cop_rated * cop_curve_eval`: i.e. `cop_scale == cop_rated` and no
    /// re-normalisation to the legacy reference occurs. This matches OCHRE's
    /// `cop_nominal * cop_curve()` convention.
    /// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py:637-640.
    #[test]
    fn cop_curve_not_normalized_uses_direct_cop_rated_multiplier() {
        let mut typed = base_typed_config();
        typed.cop = Some(DEFAULT_RATED_COP);
        typed.cop_curve_is_normalized = Some(false);
        typed.initial_tank_temp_c = Some(45.0);
        typed.setpoint_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = equipment_config(typed);

        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let ref_tank = LEGACY_COP_REF_TANK_TEMP_C;
        let e = env_with_wet_bulb(30.0, ref_wb);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        let cop_curve_eval = eq.cop_curve.evaluate(ref_wb, ref_tank);
        let expected_cop = DEFAULT_RATED_COP * cop_curve_eval;
        let expected_scale = DEFAULT_RATED_COP;

        assert!(
            (eq.cop_scale - expected_scale).abs() < 1e-9,
            "non-normalized cop_scale must equal cop_rated ({}), got {}",
            expected_scale,
            eq.cop_scale
        );

        let mut ports = ports();
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("step");

        let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
        assert!(
            (cop - expected_cop).abs() < 1e-3,
            "non-normalized COP ({cop:.4}) should match cop_rated * cop_curve_eval ({expected_cop:.4})"
        );
    }

    /// When `cop_curve_is_normalized = false` with a low-power HPWH, the COP
    /// should use the low-power curve after full replacement (blend_factor == 1.0)
    /// multiplied directly by `cop_rated`: no re-normalisation. This exercises
    /// the duplicated `cop_scale` recomputation in the low-power recalibration path.
    #[test]
    fn cop_curve_not_normalized_low_power_uses_direct_cop_rated_multiplier() {
        let mut typed = base_typed_config();
        typed.cop = Some(DEFAULT_RATED_COP);
        typed.cop_curve_is_normalized = Some(false);
        typed.low_power_hpwh = Some(true);
        typed.uniform_energy_factor = Some(5.0);
        typed.initial_tank_temp_c = Some(45.0);
        typed.setpoint_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = equipment_config(typed);

        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let ref_tank = LEGACY_COP_REF_TANK_TEMP_C;
        let e = env_with_wet_bulb(30.0, ref_wb);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        assert!(
            matches!(eq.cop_curve_selection, CopCurveSelection::LowPower),
            "a full low-power replacement selects the low-power pair, got {:?}",
            eq.cop_curve_selection
        );
        assert!(
            eq.cop_curve.coeffs == DEFAULT_LOW_POWER_COP_CURVE,
            "low-power COP curve should replace standard after full replacement"
        );

        let c = &DEFAULT_LOW_POWER_COP_CURVE;
        let lp_cop = c[0]
            + c[1] * ref_wb
            + c[2] * ref_wb * ref_wb
            + c[3] * ref_tank
            + c[4] * ref_tank * ref_tank
            + c[5] * ref_tank * ref_wb;
        let expected_cop = DEFAULT_RATED_COP * lp_cop;
        let expected_scale = DEFAULT_RATED_COP;

        assert!(
            (eq.cop_scale - expected_scale).abs() < 1e-9,
            "non-normalized low-power cop_scale must equal cop_rated ({}), got {}",
            expected_scale,
            eq.cop_scale
        );

        let mut ports = ports();
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("step");

        let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
        assert!(
            (cop - expected_cop).abs() < 1e-3,
            "non-normalized low-power COP ({cop:.4}) should match \
             cop_rated * low_power_cop_curve_eval ({expected_cop:.4})"
        );
    }

    /// Explicit `cop_curve_is_normalized: Some(true)` anchors COP to
    /// `cop_rated` at the legacy reference conditions. The curve output is
    /// re-normalised via `cop_scale`.
    #[test]
    fn cop_curve_normalized_anchors_cop_to_rated_at_legacy_reference() {
        let mut typed = base_typed_config();
        typed.cop = Some(DEFAULT_RATED_COP);
        typed.cop_curve_is_normalized = Some(true);
        typed.initial_tank_temp_c = Some(45.0);
        typed.setpoint_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = equipment_config(typed);

        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let e = env_with_wet_bulb(30.0, ref_wb);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        let mut ports = ports();
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("step");

        let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
        assert!(
            (cop - DEFAULT_RATED_COP).abs() < 1e-2,
            "normalized COP ({cop:.4}) should equal cop_rated ({}) at the legacy reference",
            DEFAULT_RATED_COP
        );
    }

    /// Both curve domains widen to `(0.0, 100.0)` C, and an opt-in normalized
    /// COP curve still anchors at the legacy `(25.0, 45.0)` reference.
    #[test]
    fn curve_bounds_widen_without_moving_the_legacy_cop_anchor() {
        assert_eq!(DEFAULT_INLET_WET_BULB_BOUNDS_C, (0.0, 100.0));
        assert_eq!(DEFAULT_TANK_TEMP_BOUNDS_C, (0.0, 100.0));
        assert_eq!(LEGACY_COP_REF_WET_BULB_C, 25.0);
        assert_eq!(LEGACY_COP_REF_TANK_TEMP_C, 45.0);

        let mut typed = base_typed_config();
        typed.cop = Some(DEFAULT_RATED_COP);
        typed.cop_curve_is_normalized = Some(true);
        let cfg = equipment_config(typed);
        let e = env(24.0);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        let cop_at_ref = eq
            .active_cop_at(LEGACY_COP_REF_WET_BULB_C, LEGACY_COP_REF_TANK_TEMP_C)
            .max(1e-6);
        assert!(
            (eq.cop_scale - DEFAULT_RATED_COP / cop_at_ref).abs() < 1e-9,
            "the normalized anchor must stay at the legacy reference, got cop_scale {}",
            eq.cop_scale
        );
    }

    // --- Inlet wet-bulb domain bounds (0.0, 100.0) C ---

    /// Dry-winter operation the old `(5.0, 45.0)` C clamp corrupted: at a
    /// 4.06 C zone wet bulb (the CZ4A January mean, at 83.4 kPa) the standard
    /// curves evaluate at their true wet bulb, so the stepped compressor
    /// power drops below the old clamped value.
    #[test]
    fn dry_winter_wet_bulb_below_five_c_is_no_longer_clamped_up() {
        let e = env_with_wet_bulb_at_pressure(17.3, 4.06, 83.4);
        let resolved =
            hares_physics::psychrometrics::zone_wet_bulb_c(&e.zones[0], e.weather.pressure_pa());
        assert!(
            (resolved - 4.06).abs() < 1e-4,
            "fixture must produce a 4.06 C zone wet bulb, got {resolved}"
        );

        let mut typed = base_typed_config();
        typed.cop = Some(3.45);
        typed.cop_curve_is_normalized = Some(false);
        typed.initial_tank_temp_c = Some(40.0);
        typed.setpoint_c = Some(55.0);
        // The 40 C tank sits below the 42 C backup handover threshold, so
        // compressor-only operation keeps the curve physics under test
        // instead of the element handover.
        typed.hp_only_mode = Some(true);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let cap_mult = eq.telemetry().get(tk::CAP_MULT).unwrap();
        assert!(
            (cap_mult - 0.700716860400).abs() < 1e-9,
            "CAP_MULT at an unclamped 4.06 C wet bulb must be 0.700716860400, got {cap_mult}"
        );
        let cop = eq.telemetry().get(tk::COP).unwrap();
        assert!(
            (cop - 2.495528720514).abs() < 1e-9,
            "COP at an unclamped 4.06 C wet bulb must be 2.495528720514, got {cop}"
        );
        let power = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
        assert!(
            (power - 336.946726185868).abs() < 1e-6,
            "the unclamped dry-winter wet bulb must step 336.946726185868 W, got {power}"
        );
    }

    /// Hot low-power operation the old `(5.0, 45.0)` C clamp corrupted: at a
    /// 48.0 C zone wet bulb the pure low-power curves evaluate at their true
    /// wet bulb instead of clamping down to 45.0 C.
    #[test]
    fn hot_low_power_wet_bulb_above_45_c_is_no_longer_clamped_down() {
        let e = env_with_wet_bulb(55.0, 48.0);
        let resolved =
            hares_physics::psychrometrics::zone_wet_bulb_c(&e.zones[0], e.weather.pressure_pa());
        assert!(
            (resolved - 48.0).abs() < 1e-4,
            "fixture must produce a 48.0 C zone wet bulb, got {resolved}"
        );

        let mut typed = base_typed_config();
        typed.cop = Some(3.45);
        typed.cop_curve_is_normalized = Some(false);
        typed.uniform_energy_factor = Some(5.0);
        typed.initial_tank_temp_c = Some(45.0);
        typed.setpoint_c = Some(55.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");
        assert!(
            matches!(eq.cop_curve_selection, CopCurveSelection::LowPower),
            "a UEF 5.0 unit must select the pure low-power pair"
        );

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let cap_mult = eq.telemetry().get(tk::CAP_MULT).unwrap();
        assert!(
            (cap_mult - 2.587357500000).abs() < 1e-9,
            "CAP_MULT at an unclamped 48.0 C wet bulb must be 2.587357500000, got {cap_mult}"
        );
        let cop = eq.telemetry().get(tk::COP).unwrap();
        assert!(
            (cop - 6.793544730000).abs() < 1e-9,
            "COP at an unclamped 48.0 C wet bulb must be 6.793544730000, got {cop}"
        );
        let power = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
        assert!(
            (power - 457.026357137123).abs() < 1e-6,
            "the unclamped hot low-power wet bulb must step 457.026357137123 W, got {power}"
        );
    }

    /// A sub-freezing wet bulb clamps to the exact `0.0` C lower bound: both
    /// a -5.0 C and a 0.0 C inlet evaluate the identical `0.0` C polynomial
    /// values, and the stepped compressor power stays finite and physical.
    #[test]
    fn sub_freezing_wet_bulb_evaluates_the_exact_zero_c_lower_bound() {
        // A 2 C zone with very dry air resolves a -5.0 C wet bulb. The
        // standard ambient lockout is overridden so the fixture isolates the
        // curve-domain lower bound, not the lockout.
        let mut typed = base_typed_config();
        typed.cop = Some(3.45);
        typed.cop_curve_is_normalized = Some(false);
        typed.min_ambient_temp_c = Some(-30.0);
        typed.initial_tank_temp_c = Some(50.0);
        typed.setpoint_c = Some(55.0);
        let cfg = equipment_config(typed);

        let mut cap_by_case = Vec::new();
        for wet_bulb in [-5.0, 0.0] {
            let e = env_with_wet_bulb(2.0, wet_bulb);
            let resolved = hares_physics::psychrometrics::zone_wet_bulb_c(
                &e.zones[0],
                e.weather.pressure_pa(),
            );
            // The wet-bulb inverse solver converges to ~0.02 C, so the
            // fixture round-trip holds only to that tolerance.
            assert!(
                (resolved - wet_bulb).abs() < 0.05,
                "fixture must produce a {wet_bulb} C zone wet bulb, got {resolved}"
            );
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &e).expect("init should succeed");
            cap_by_case.push((
                eq.active_capacity_at(resolved, 50.0),
                eq.active_cop_at(resolved, 50.0),
            ));
            if wet_bulb < 0.0 {
                let mut p = ports();
                eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
                let power = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
                assert!(
                    (power - 296.561502451543).abs() < 1e-6,
                    "the clamped -5.0 C wet bulb must step 296.561502451543 W, got {power}"
                );
            }
        }

        let (cap_sub_freezing, cop_sub_freezing) = cap_by_case[0];
        let (cap_at_zero, cop_at_zero) = cap_by_case[1];
        assert_eq!(
            cap_sub_freezing, cap_at_zero,
            "the 0.0 C lower bound must make -5.0 C and 0.0 C identical"
        );
        assert_eq!(
            cop_sub_freezing, cop_at_zero,
            "the 0.0 C lower bound must make -5.0 C and 0.0 C identical"
        );
        assert!((cap_at_zero - 0.468).abs() < 1e-12);
        assert!((cop_at_zero - 0.5489).abs() < 1e-12);
    }

    /// Every curve selection carries the OpenStudio-HPXML/EnergyPlus
    /// `(0.0, 100.0)` C domain on both axes, the `115.0` C inlet evaluates the
    /// exact `100.0` C polynomial oracle, and a low-power inlet of `60.0` C
    /// (unreachable under the old `45.0` C clamp) evaluates unclamped.
    #[test]
    fn inlet_wet_bulb_domain_holds_across_curve_selections_and_upper_boundary() {
        for (label, low_power_hpwh, uef) in [
            ("standard", None, None),
            ("blended", None, Some(4.85)),
            ("low-power", Some(true), Some(5.0)),
        ] {
            let mut typed = base_typed_config();
            typed.cop = Some(3.45);
            typed.low_power_hpwh = low_power_hpwh;
            typed.uniform_energy_factor = uef;
            let cfg = equipment_config(typed);
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &env(24.0)).expect("init should succeed");

            let mut curves = vec![("cop", eq.cop_curve), ("capacity", eq.capacity_curve)];
            if let Some(lp_cop) = eq.low_power_cop_curve {
                curves.push(("low-power cop", lp_cop));
                curves.push(("low-power capacity", eq.low_power_capacity_curve.unwrap()));
            }
            for (name, curve) in &curves {
                assert_eq!(
                    curve.x1_bounds,
                    (0.0, 100.0),
                    "{label} {name} wet-bulb domain must widen to (0.0, 100.0) C"
                );
                assert_eq!(
                    curve.x2_bounds,
                    (0.0, 100.0),
                    "{label} {name} tank domain must stay (0.0, 100.0) C"
                );
                let at_100 = curve.evaluate(100.0, 45.0);
                assert_eq!(
                    curve.evaluate(115.0, 45.0),
                    at_100,
                    "{label} {name} must clamp a 115.0 C inlet onto the 100.0 C oracle"
                );
                assert_eq!(
                    at_100,
                    hares_physics::biquadratic::biquadratic(&curve.coeffs, 100.0, 45.0),
                    "{label} {name} must evaluate the unclamped 100.0 C polynomial"
                );
            }

            if matches!(eq.cop_curve_selection, CopCurveSelection::LowPower) {
                let at_60 = eq.cop_curve.evaluate(60.0, 45.0);
                assert_eq!(
                    at_60,
                    hares_physics::biquadratic::biquadratic(&eq.cop_curve.coeffs, 60.0, 45.0),
                    "the low-power curve must evaluate a 60.0 C inlet unclamped"
                );
            }
        }
    }

    /// The default (`cop_curve_is_normalized: None`) is direct OCHRE scaling:
    /// `cop_scale == cop_rated`, so COP equals `cop_rated * cop_curve(T_wb, T_tank)`
    /// on both a standard and a pure low-power unit, with the capacity curve
    /// left unnormalized.
    #[test]
    fn cop_curve_default_uses_direct_ochre_scaling() {
        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let ref_tank = LEGACY_COP_REF_TANK_TEMP_C;
        let e = env_with_wet_bulb(30.0, ref_wb);

        for low_power in [false, true] {
            let mut typed = base_typed_config();
            typed.cop = Some(DEFAULT_RATED_COP);
            // None is the default direct-scaling selection.
            typed.cop_curve_is_normalized = None;
            typed.low_power_hpwh = Some(low_power);
            typed.uniform_energy_factor = low_power.then_some(5.0);
            typed.initial_tank_temp_c = Some(45.0);
            typed.setpoint_c = Some(55.0);
            typed.draw_flow_rate_kg_s = Some(0.0);
            let cfg = equipment_config(typed);
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &e).expect("init should succeed");

            assert!(
                (eq.cop_scale - DEFAULT_RATED_COP).abs() < 1e-9,
                "default cop_scale must equal cop_rated ({DEFAULT_RATED_COP}), got {} \
                 for low_power={low_power}",
                eq.cop_scale
            );

            let mut ports = ports();
            eq.step(&e, Duration::from_secs(60), &mut ports)
                .expect("step");
            let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
            let expected = DEFAULT_RATED_COP * eq.cop_curve.evaluate(ref_wb, ref_tank);
            assert!(
                (cop - expected).abs() < 1e-3,
                "default COP ({cop:.4}) must equal cop_rated * cop_curve ({expected:.4}) \
                 for low_power={low_power}"
            );
        }
    }

    /// Explicit `cop_curve_is_normalized: Some(true)` on a pure low-power unit
    /// anchors the low-power curve to `cop_rated` at the legacy reference.
    #[test]
    fn cop_curve_normalized_low_power_anchors_cop_to_rated_at_legacy_reference() {
        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let e = env_with_wet_bulb(30.0, ref_wb);

        let mut typed = base_typed_config();
        typed.cop = Some(DEFAULT_RATED_COP);
        typed.cop_curve_is_normalized = Some(true);
        typed.low_power_hpwh = Some(true);
        typed.uniform_energy_factor = Some(5.0);
        typed.initial_tank_temp_c = Some(45.0);
        typed.setpoint_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        let mut ports = ports();
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("step");
        let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
        assert!(
            (cop - DEFAULT_RATED_COP).abs() < 1e-2,
            "low-power normalized COP ({cop:.4}) must equal cop_rated ({DEFAULT_RATED_COP}) \
             at the legacy reference"
        );
    }

    /// Explicit `cop_curve_is_normalized: Some(true)` anchors the blended
    /// standard/low-power cross-fade to `cop_rated` at the legacy reference:
    /// `cop_scale = cop_rated / ((1 - w) * std(ref) + w * lp(ref))`.
    #[test]
    fn cop_curve_normalized_blended_anchors_cop_to_rated_at_legacy_reference() {
        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let ref_tank = LEGACY_COP_REF_TANK_TEMP_C;
        let e = env_with_wet_bulb(30.0, ref_wb);

        let mut typed = base_typed_config();
        typed.cop = Some(DEFAULT_RATED_COP);
        typed.cop_curve_is_normalized = Some(true);
        typed.low_power_hpwh = None;
        typed.uniform_energy_factor = Some(4.85);
        typed.compressor_power_w = Some(1_499.4);
        typed.initial_tank_temp_c = Some(45.0);
        typed.setpoint_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        let weight = 0.25;
        assert!(
            matches!(
                eq.cop_curve_selection,
                CopCurveSelection::Blended { weight: w } if (w - weight).abs() < 1e-6
            ),
            "UEF 4.85 must resolve a 0.25 blend weight, got {:?}",
            eq.cop_curve_selection
        );
        let std_at_ref = DEFAULT_COP_CURVE[0]
            + DEFAULT_COP_CURVE[1] * ref_wb
            + DEFAULT_COP_CURVE[2] * ref_wb * ref_wb
            + DEFAULT_COP_CURVE[3] * ref_tank
            + DEFAULT_COP_CURVE[4] * ref_tank * ref_tank
            + DEFAULT_COP_CURVE[5] * ref_tank * ref_wb;
        let c = &DEFAULT_LOW_POWER_COP_CURVE;
        let lp_at_ref = c[0]
            + c[1] * ref_wb
            + c[2] * ref_wb * ref_wb
            + c[3] * ref_tank
            + c[4] * ref_tank * ref_tank
            + c[5] * ref_tank * ref_wb;
        let blended_at_ref = (1.0 - weight) * std_at_ref + weight * lp_at_ref;
        let expected_scale = DEFAULT_RATED_COP / blended_at_ref;
        assert!(
            (eq.cop_scale - expected_scale).abs() < 1e-9,
            "blended normalized cop_scale must be cop_rated / blended(ref) \
             ({expected_scale}), got {}",
            eq.cop_scale
        );

        let mut ports = ports();
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("step");
        let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
        assert!(
            (cop - DEFAULT_RATED_COP).abs() < 1e-2,
            "blended normalized COP ({cop:.4}) must equal cop_rated ({DEFAULT_RATED_COP}) \
             at the legacy reference"
        );
    }

    /// A blended unit uses its active curve under either COP scaling
    /// convention, while the capacity curve stays unnormalized in both.
    #[test]
    fn blended_cop_scaling_uses_the_active_curve_without_normalizing_capacity() {
        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let ref_tank = LEGACY_COP_REF_TANK_TEMP_C;
        let mut e = env(30.0);
        e.weather.outdoor_temp_c = 30.0;
        e.weather.outdoor_wet_bulb_c = ref_wb;
        let evaluate = |c: &[f64; 6]| {
            c[0] + c[1] * ref_wb
                + c[2] * ref_wb * ref_wb
                + c[3] * ref_tank
                + c[4] * ref_tank * ref_tank
                + c[5] * ref_tank * ref_wb
        };
        let weight = 0.25;
        let blended_cop = (1.0 - weight) * evaluate(&DEFAULT_COP_CURVE)
            + weight * evaluate(&DEFAULT_LOW_POWER_COP_CURVE);
        let expected_capacity = (1.0 - weight) * evaluate(&DEFAULT_CAPACITY_CURVE)
            + weight * evaluate(&DEFAULT_LOW_POWER_CAPACITY_CURVE);

        for normalized in [false, true] {
            let mut typed = base_typed_config();
            typed.cop = Some(DEFAULT_RATED_COP);
            typed.cop_curve_is_normalized = Some(normalized);
            typed.low_power_hpwh = None;
            typed.uniform_energy_factor = Some(4.85);
            typed.compressor_power_w = Some(1_499.4);
            typed.initial_tank_temp_c = Some(ref_tank);
            typed.setpoint_c = Some(55.0);
            typed.draw_flow_rate_kg_s = Some(0.0);
            typed.zone_id = None;
            typed.zone_type = Some("outside".to_string());
            let cfg = equipment_config(typed);
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &e).expect("init should succeed");

            let mut ports = ports();
            eq.step(&e, Duration::from_secs(60), &mut ports)
                .expect("step");

            let expected_cop = if normalized {
                DEFAULT_RATED_COP
            } else {
                DEFAULT_RATED_COP * blended_cop
            };
            let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
            assert!(
                (cop - expected_cop).abs() < 1e-9,
                "blended COP ({cop}) must equal {expected_cop} for normalized={normalized}"
            );
            let capacity = eq
                .telemetry()
                .get(tk::CAP_MULT)
                .expect("capacity telemetry");
            assert!(
                (capacity - expected_capacity).abs() < 1e-9,
                "capacity ({capacity}) must stay at the unnormalized blend \
                 ({expected_capacity}) for normalized={normalized}"
            );
        }
    }

    /// Reinitializing a blended unit as standard clears the old low-power
    /// pair, so the next step uses only the standard COP and capacity curves.
    #[test]
    fn reinitialization_clears_the_previous_blended_curve_pair() {
        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let ref_tank = LEGACY_COP_REF_TANK_TEMP_C;
        let e = env_with_wet_bulb(30.0, ref_wb);

        let mut blended = base_typed_config();
        blended.cop = Some(DEFAULT_RATED_COP);
        blended.low_power_hpwh = None;
        blended.uniform_energy_factor = Some(4.85);
        blended.compressor_power_w = Some(1_499.4);
        blended.initial_tank_temp_c = Some(ref_tank);
        blended.setpoint_c = Some(55.0);
        let blended_cfg = equipment_config(blended);
        let mut eq = HeatPumpWH::new(blended_cfg.clone());
        eq.init(&blended_cfg, &e).expect("blended init");

        let mut standard = base_typed_config();
        standard.cop = Some(DEFAULT_RATED_COP);
        standard.low_power_hpwh = Some(false);
        standard.uniform_energy_factor = None;
        standard.initial_tank_temp_c = Some(ref_tank);
        standard.setpoint_c = Some(55.0);
        let standard_cfg = equipment_config(standard);
        eq.init(&standard_cfg, &e).expect("standard reinit");

        let mut ports = ports();
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("step after standard reinit");
        let expected_cop = DEFAULT_RATED_COP * eq.cop_curve.evaluate(ref_wb, ref_tank);
        let cop = eq.telemetry().get(tk::COP).expect("COP telemetry");
        assert!(
            (cop - expected_cop).abs() < 1e-3,
            "standard reinit COP ({cop}) must exclude the previous blend ({expected_cop})"
        );
        let expected_cap = eq.capacity_curve.evaluate(ref_wb, ref_tank);
        let cap = eq
            .telemetry()
            .get(tk::CAP_MULT)
            .expect("capacity telemetry");
        assert!(
            (cap - expected_cap).abs() < 1e-3,
            "standard reinit capacity ({cap}) must exclude the previous blend ({expected_cap})"
        );
    }

    /// The observe event reports the active curve and weight reached through
    /// real equipment initialization for every curve-selection branch.
    #[cfg(feature = "observe")]
    #[test]
    fn observe_curve_selection_event_reports_active_curve_and_weight() {
        let mut standard = base_typed_config();
        standard.low_power_hpwh = Some(false);
        let standard_log = capture_curve_selection_init(standard);
        assert!(
            standard_log.contains("HPWH curve selection")
                && standard_log.contains("curve_set=\"standard\"")
                && standard_log.contains("blend_factor=0.0"),
            "standard initialization emitted: {standard_log}"
        );

        let mut blended = base_typed_config();
        blended.low_power_hpwh = None;
        blended.uniform_energy_factor = Some(4.85);
        blended.compressor_power_w = Some(1_499.4);
        let blended_log = capture_curve_selection_init(blended);
        assert!(
            blended_log.contains("curve_set=\"blended\""),
            "blended initialization emitted: {blended_log}"
        );

        let mut low_power = base_typed_config();
        low_power.low_power_hpwh = Some(true);
        low_power.uniform_energy_factor = Some(5.0);
        let low_power_log = capture_curve_selection_init(low_power);
        assert!(
            low_power_log.contains("curve_set=\"low_power\"")
                && low_power_log.contains("blend_factor=1.0"),
            "pure low-power initialization emitted: {low_power_log}"
        );
    }

    /// Regression test: with default curve coefficients and non-normalized path,
    /// COP at ref (25 °C wet-bulb, 45 °C tank) ≈ 3.88 matching OCHRE's
    /// `cop_nominal * curve()` convention, while the normalized path produces
    /// COP = cop_rated = 3.45.
    /// With DEFAULT_COP_CURVE: cop_curve(25, 45) ≈ 1.124.
    /// - OCHRE convention: COP = 3.45 * 1.124 ≈ 3.88
    /// - HARES anchoring:   COP = 3.45 (anchored to rated at the legacy reference)
    #[test]
    fn non_normalized_cop_matches_ochre_convention_at_reference_conditions() {
        let ref_wb = LEGACY_COP_REF_WET_BULB_C;
        let ref_tank = LEGACY_COP_REF_TANK_TEMP_C;
        let cop_at_ref = DEFAULT_COP_CURVE[0]
            + DEFAULT_COP_CURVE[1] * ref_wb
            + DEFAULT_COP_CURVE[2] * ref_wb * ref_wb
            + DEFAULT_COP_CURVE[3] * ref_tank
            + DEFAULT_COP_CURVE[4] * ref_tank * ref_tank
            + DEFAULT_COP_CURVE[5] * ref_tank * ref_wb;

        let expected_ochre_cop = DEFAULT_RATED_COP * cop_at_ref;
        let expected_anchored_cop = DEFAULT_RATED_COP;

        let e = env_with_wet_bulb(30.0, ref_wb);

        // --- Non-normalized (OCHRE convention) ---
        let mut typed_ochre = base_typed_config();
        typed_ochre.cop = Some(DEFAULT_RATED_COP);
        typed_ochre.cop_curve_is_normalized = Some(false);
        typed_ochre.initial_tank_temp_c = Some(45.0);
        typed_ochre.setpoint_c = Some(55.0);
        typed_ochre.draw_flow_rate_kg_s = Some(0.0);
        let cfg_ochre = equipment_config(typed_ochre);
        let mut eq_ochre = HeatPumpWH::new(cfg_ochre.clone());
        eq_ochre.init(&cfg_ochre, &e).expect("init");
        let mut ports_ochre = ports();
        eq_ochre
            .step(&e, Duration::from_secs(60), &mut ports_ochre)
            .expect("step");
        let cop_ochre = eq_ochre.telemetry().get(tk::COP).expect("COP");

        // --- Normalized (HARES anchoring) ---
        let mut typed_anchored = base_typed_config();
        typed_anchored.cop = Some(DEFAULT_RATED_COP);
        typed_anchored.cop_curve_is_normalized = Some(true);
        typed_anchored.initial_tank_temp_c = Some(45.0);
        typed_anchored.setpoint_c = Some(55.0);
        typed_anchored.draw_flow_rate_kg_s = Some(0.0);
        let cfg_anchored = equipment_config(typed_anchored);
        let mut eq_anchored = HeatPumpWH::new(cfg_anchored.clone());
        eq_anchored.init(&cfg_anchored, &e).expect("init");
        let mut ports_anchored = ports();
        eq_anchored
            .step(&e, Duration::from_secs(60), &mut ports_anchored)
            .expect("step");
        let cop_anchored = eq_anchored.telemetry().get(tk::COP).expect("COP");

        assert!(
            (cop_ochre - expected_ochre_cop).abs() < 1e-3,
            "non-normalized COP ({cop_ochre:.4}) should match OCHRE convention \
             cop_rated * cop_curve(ref) = {expected_ochre_cop:.4}"
        );
        assert!(
            (cop_anchored - expected_anchored_cop).abs() < 1e-2,
            "normalized COP ({cop_anchored:.4}) should equal cop_rated ({expected_anchored_cop}) \
             at the legacy reference"
        );
    }

    /// `provenance_lines()` must emit the two `# eq` provenance records the
    /// run's provenance surface carries.  This test guards against
    /// format-string typos, field-order swaps, and precision regressions in
    /// the trait override.
    #[test]
    fn provenance_lines_reports_cop_curve_is_normalized_and_cop_scale() {
        let mut typed = base_typed_config();
        typed.cop = Some(DEFAULT_RATED_COP);
        typed.cop_curve_is_normalized = Some(false);
        let cfg = equipment_config(typed);

        let e = env(24.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).expect("init should succeed");

        let lines = eq.provenance_lines();
        assert_eq!(
            lines.len(),
            2,
            "provenance_lines must return exactly 2 lines"
        );

        assert_eq!(lines[0], "# eq cop_curve_is_normalized: HPWH -> false");
        assert_eq!(lines[1], "# eq cop_scale: HPWH -> 3.4500");
    }

    /// Coarse-step (sub-stepping) behaviour: exact nanosecond partitioning,
    /// single-step equivalence, mid-hour control, energy aggregation, schedule
    /// cursor discipline, and allocation behaviour.
    mod coarse_step_tests {
        use std::sync::Arc;
        use std::time::Duration;

        use hares_types::{
            BoundaryPolicy, ControlSignal, DRLevel, DutyCycleComponent, EnvironmentState,
            OperatingMode, PortSlots, ScheduleSource, ThermalCategory, telemetry_keys as tk,
        };

        use super::super::{HeatPumpWH, MAX_HPWH_SUBSTEP_NS, partition_substeps};
        use super::{base_typed_config, env, equipment_config, ports};
        use crate::{Equipment, HeatPumpWaterHeaterConfig};

        fn hpwh(typed: HeatPumpWaterHeaterConfig, env: &EnvironmentState) -> HeatPumpWH {
            let cfg = equipment_config(typed);
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, env).expect("init should succeed");
            eq
        }

        fn shared_source(values: &[f64]) -> ScheduleSource {
            ScheduleSource::Shared {
                data: Arc::from(values.to_vec().into_boxed_slice()),
                cursor: 0,
                boundary: BoundaryPolicy::Clamp,
            }
        }

        fn cursor_of(source: &Option<ScheduleSource>) -> usize {
            match source {
                Some(ScheduleSource::Shared { cursor, .. }) => *cursor,
                other => panic!("expected a shared schedule source, got {other:?}"),
            }
        }

        fn state_bits(eq: &HeatPumpWH) -> (Vec<u64>, bool, bool, Option<u64>, Option<u64>) {
            (
                eq.tank.node_temps().iter().map(|t| t.to_bits()).collect(),
                eq.compressor_on,
                eq.backup_on,
                eq.compressor_on_since_s.map(f64::to_bits),
                eq.compressor_off_since_s.map(f64::to_bits),
            )
        }

        fn assert_same_state(a: &HeatPumpWH, b: &HeatPumpWH, label: &str) {
            assert_eq!(state_bits(a), state_bits(b), "{label}: state differs");
        }

        /// One coarse step and the equivalent sequence of fine steps over the
        /// same interval must reach a bit-identical tank, dispatch, and timer
        /// state, agree on stored energy exactly, and agree on the electrical
        /// and zone-sensible energy and the fluid supply temperature to machine
        /// precision.
        fn assert_coarse_matches_fine(
            typed: HeatPumpWaterHeaterConfig,
            environment: &EnvironmentState,
            coarse_dt: Duration,
            fine_dt: Duration,
            label: &str,
        ) -> PortSlots {
            let e = environment;
            let mut coarse = hpwh(typed.clone(), e);
            let mut fine = hpwh(typed, e);
            let initial_stored_j = coarse.stored_energy_j().expect("tank stored energy");
            let mut p_coarse = ports();
            coarse.step(e, coarse_dt, &mut p_coarse).unwrap();

            let n = coarse_dt.as_secs() / fine_dt.as_secs();
            let mut fine_electrical_j = 0.0;
            let mut fine_reactive_j = 0.0;
            let mut fine_switchover_j = 0.0;
            let mut fine_zone_j = 0.0;
            let mut fine_latent_j = 0.0;
            let mut fine_wall_j = 0.0;
            let mut fine_unmet_j = 0.0;
            let mut fine_compressor_j = 0.0;
            let mut fine_backup_j = 0.0;
            let mut fine_delivered_hp_j = 0.0;
            let mut fine_delivered_er_j = 0.0;
            let mut fine_fluid_out_j = 0.0;
            let mut fine_fluid_in_j = 0.0;
            let mut fine_cap_mult_on_s = 0.0;
            let mut fine_hp_on_s = 0.0;
            let mut fine_nominal_j = 0.0;
            let mut fine_applied_skin_j = 0.0;
            let mut fine_fluid = hares_types::FluidAccumulator::new(
                hares_types::LoopId(1),
                hares_types::FluidType::Water,
            );
            for _ in 0..n {
                let dt_s = fine_dt.as_secs_f64();
                let applied_skin_w: f64 = fine
                    .tank
                    .ua_per_node()
                    .iter()
                    .zip(fine.tank.node_temps())
                    .map(|(&ua, &temp)| ua * (temp - e.zones[0].temperature_c))
                    .sum();
                fine_applied_skin_j += applied_skin_w * dt_s;

                let mut p = ports();
                fine.step(e, fine_dt, &mut p).unwrap();
                fine_electrical_j += p.electrical.load_power_w * dt_s;
                fine_reactive_j += p.electrical.reactive_power_var * dt_s;
                fine_switchover_j += p.electrical.switchover_unserved_w * dt_s;
                fine_zone_j += p.thermal[0]
                    .sensible_for_category(ThermalCategory::HvacDehumidification)
                    * dt_s;
                fine_latent_j += p.thermal[0].latent_gain_w * dt_s;

                let compressor_w = fine.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
                let backup_w = fine.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap();
                let extraction_w = fine.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap();
                fine_compressor_j += compressor_w * dt_s;
                fine_backup_j += backup_w * dt_s;
                fine_delivered_hp_j += (extraction_w + compressor_w) * dt_s;
                fine_delivered_er_j += backup_w * fine.backup_efficiency * dt_s;
                fine_fluid_out_j += p.fluid[0].total_flow_kg_s
                    * p.fluid[0].mean_supply_temp_c
                    * hares_physics::constants::CP_LIQUID_WATER_J_KG_K
                    * dt_s;
                fine_fluid_in_j += p.fluid[0].total_flow_kg_s
                    * p.fluid[0].mean_return_temp_c
                    * hares_physics::constants::CP_LIQUID_WATER_J_KG_K
                    * dt_s;
                fine_wall_j += fine.telemetry().get(tk::WALL_SENSIBLE_GAIN_W).unwrap() * dt_s;
                fine_unmet_j += fine.telemetry().get(tk::UNMET_LOAD_W).unwrap() * dt_s;
                fine_nominal_j += fine.nominal_electric_draw_w().unwrap_or(0.0) * dt_s;
                if compressor_w > 0.0 {
                    fine_cap_mult_on_s += fine.telemetry().get(tk::CAP_MULT).unwrap() * dt_s;
                    fine_hp_on_s += dt_s;
                }
                fine_fluid
                    .add(
                        p.fluid[0].total_flow_kg_s,
                        p.fluid[0].mean_supply_temp_c,
                        p.fluid[0].mean_return_temp_c,
                        None,
                        hares_types::HeatTransferDirection::Source,
                    )
                    .unwrap();
            }

            assert_same_state(&coarse, &fine, label);
            assert_eq!(
                coarse.stored_energy_j().map(f64::to_bits),
                fine.stored_energy_j().map(f64::to_bits),
                "{label}: stored energy must match exactly"
            );

            let dt_s = coarse_dt.as_secs_f64();
            let coarse_electrical_j = p_coarse.electrical.load_power_w * dt_s;
            let coarse_reactive_j = p_coarse.electrical.reactive_power_var * dt_s;
            let coarse_switchover_j = p_coarse.electrical.switchover_unserved_w * dt_s;
            let coarse_zone_j = p_coarse.thermal[0]
                .sensible_for_category(ThermalCategory::HvacDehumidification)
                * dt_s;
            let coarse_compressor_j =
                coarse.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap() * dt_s;
            let coarse_backup_j =
                coarse.telemetry().get(tk::BACKUP_ELEMENT_POWER_W).unwrap() * dt_s;
            let coarse_delivered_hp_j =
                (coarse.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap()
                    + coarse.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap())
                    * dt_s;
            let coarse_skin_j = coarse.telemetry().get(tk::SKIN_LOSS_W).unwrap() * dt_s;
            let coarse_wall_j = coarse.telemetry().get(tk::WALL_SENSIBLE_GAIN_W).unwrap() * dt_s;
            let coarse_delivered_er_j = coarse_backup_j * coarse.backup_efficiency;
            let coarse_fluid_out_j = p_coarse.fluid[0].total_flow_kg_s
                * p_coarse.fluid[0].mean_supply_temp_c
                * hares_physics::constants::CP_LIQUID_WATER_J_KG_K
                * dt_s;
            let coarse_fluid_in_j = p_coarse.fluid[0].total_flow_kg_s
                * p_coarse.fluid[0].mean_return_temp_c
                * hares_physics::constants::CP_LIQUID_WATER_J_KG_K
                * dt_s;
            assert!(
                (coarse_electrical_j - fine_electrical_j).abs() <= 1e-6,
                "{label}: electrical energy disagrees: {coarse_electrical_j} vs {fine_electrical_j}"
            );
            assert!(
                (coarse_reactive_j - fine_reactive_j).abs() <= 1e-6,
                "{label}: reactive energy disagrees: {coarse_reactive_j} vs {fine_reactive_j}"
            );
            assert!(
                (coarse_switchover_j - fine_switchover_j).abs() <= 1e-6,
                "{label}: switchover-unserved energy disagrees: {coarse_switchover_j} vs {fine_switchover_j}"
            );
            assert!(
                (coarse_zone_j - fine_zone_j).abs() <= 1e-6,
                "{label}: zone sensible energy disagrees: {coarse_zone_j} vs {fine_zone_j}"
            );
            for (channel, coarse_j, fine_j) in [
                (
                    "latent",
                    p_coarse.thermal[0].latent_gain_w * dt_s,
                    fine_latent_j,
                ),
                ("wall", coarse_wall_j, fine_wall_j),
                (
                    "unmet-load",
                    coarse.telemetry().get(tk::UNMET_LOAD_W).unwrap() * dt_s,
                    fine_unmet_j,
                ),
                ("compressor", coarse_compressor_j, fine_compressor_j),
                ("backup", coarse_backup_j, fine_backup_j),
                (
                    "nominal ZIP weight",
                    coarse.nominal_electric_draw_w().unwrap_or(0.0) * dt_s,
                    fine_nominal_j,
                ),
            ] {
                assert!(
                    (coarse_j - fine_j).abs() <= 1e-6,
                    "{label}: {channel} energy disagrees: {coarse_j} vs {fine_j}"
                );
            }
            assert!(
                (coarse_skin_j - fine_applied_skin_j).abs() <= 1e-6,
                "{label}: jacket energy must match the independent pre-substep UA integral: \
                 {coarse_skin_j} vs {fine_applied_skin_j}"
            );
            // Close the tank's first law independently at the equipment
            // boundary. The volume-weighted tank mixing and temperature-
            // dependent density convention leave a small, bounded residual;
            // the coarse and fine residuals themselves must agree exactly.
            let first_law_residual = |final_stored_j: f64,
                                      delivered_hp_j: f64,
                                      delivered_er_j: f64,
                                      skin_j: f64,
                                      fluid_out_j: f64,
                                      fluid_in_j: f64| {
                final_stored_j - initial_stored_j - delivered_hp_j - delivered_er_j
                    + skin_j
                    + fluid_out_j
                    - fluid_in_j
            };
            let coarse_residual_j = first_law_residual(
                coarse.stored_energy_j().unwrap(),
                coarse_delivered_hp_j,
                coarse_delivered_er_j,
                coarse_skin_j,
                coarse_fluid_out_j,
                coarse_fluid_in_j,
            );
            let fine_residual_j = first_law_residual(
                fine.stored_energy_j().unwrap(),
                fine_delivered_hp_j,
                fine_delivered_er_j,
                fine_applied_skin_j,
                fine_fluid_out_j,
                fine_fluid_in_j,
            );
            assert!(
                (coarse_residual_j - fine_residual_j).abs() <= 1e-6,
                "{label}: tank first-law residuals disagree: \
                 {coarse_residual_j} vs {fine_residual_j}"
            );
            assert!(
                coarse_residual_j.abs() <= 250_000.0,
                "{label}: fixed-volume density-convention residual is unbounded: \
                 {coarse_residual_j} J"
            );
            let coarse_jacket_j =
                p_coarse.thermal[0].sensible_for_category(ThermalCategory::JacketLoss) * dt_s;
            assert!(
                (coarse_jacket_j - coarse_wall_j - coarse_skin_j).abs() <= 1e-6,
                "{label}: jacket port must contain wall and applied skin energy: \
                 {coarse_jacket_j} vs {} + {coarse_skin_j}",
                coarse_wall_j
            );
            if fine_compressor_j > 0.0 {
                let expected_cop = (fine_delivered_hp_j / fine_compressor_j).clamp(0.0, 8.0);
                assert!(
                    (coarse.telemetry().get(tk::COP).unwrap() - expected_cop).abs() <= 1e-9,
                    "{label}: effective COP must be delivered heat over compressor electricity"
                );
                assert!(
                    (coarse_delivered_hp_j - fine_delivered_hp_j).abs() <= 1e-6,
                    "{label}: delivered heat-pump energy disagrees"
                );
            }
            if fine_hp_on_s > 0.0 {
                let expected_cap_mult = fine_cap_mult_on_s / fine_hp_on_s;
                assert!(
                    (coarse.telemetry().get(tk::CAP_MULT).unwrap() - expected_cap_mult).abs()
                        <= 1e-9,
                    "{label}: capacity multiplier must average over compressor-on time"
                );
            }
            assert!(
                (p_coarse.fluid[0].total_flow_kg_s * dt_s
                    - fine_fluid.total_flow_kg_s * fine_dt.as_secs_f64())
                .abs()
                    <= 1e-9,
                "{label}: fluid mass disagrees"
            );
            assert!(
                (coarse.draw_tracker.current_hour_volume_l
                    - fine.draw_tracker.current_hour_volume_l)
                    .abs()
                    <= 1e-9,
                "{label}: draw-volume tracking must sum the same substep volumes"
            );
            if p_coarse.fluid[0].total_flow_kg_s > 0.0 {
                assert!(
                    (p_coarse.fluid[0].mean_supply_temp_c - fine_fluid.mean_supply_temp_c).abs()
                        < 1e-9,
                    "{label}: fluid supply temperature must match FluidAccumulator: \
                     {} vs {}",
                    p_coarse.fluid[0].mean_supply_temp_c,
                    fine_fluid.mean_supply_temp_c
                );
            }

            p_coarse
        }

        #[test]
        fn partition_substeps_conserves_nanoseconds_exactly() {
            for dt in [
                Duration::ZERO,
                Duration::from_secs(60),
                Duration::from_secs(300),
                Duration::from_secs(300) + Duration::from_nanos(1),
                Duration::from_secs(900),
                Duration::from_secs(900) + Duration::from_nanos(1),
                Duration::from_secs(3600),
                Duration::from_secs(86400),
            ] {
                let (n, base_ns, rem_ns) =
                    partition_substeps(dt, "HPWH").expect("partition must succeed");
                if dt.is_zero() {
                    assert_eq!((n, base_ns, rem_ns), (0, 0, 0));
                    continue;
                }
                let total: u128 = (0..n)
                    .map(|k| base_ns + u128::from((k as u128) < rem_ns))
                    .sum();
                assert_eq!(total, dt.as_nanos(), "substeps must sum to {dt:?} exactly");
                assert!(rem_ns < n as u128, "remainder must be below the count");
                for k in 0..n {
                    let sub_ns = base_ns + u128::from((k as u128) < rem_ns);
                    assert!(sub_ns > 0, "substep {k} of {dt:?} must be positive");
                    assert!(
                        sub_ns <= MAX_HPWH_SUBSTEP_NS,
                        "substep {k} of {dt:?} exceeds the ceiling: {sub_ns}"
                    );
                }
            }
            assert_eq!(
                partition_substeps(Duration::from_secs(900), "HPWH").unwrap(),
                (3, 300_000_000_000, 0)
            );
            assert_eq!(
                partition_substeps(Duration::from_secs(3600), "HPWH").unwrap(),
                (12, 300_000_000_000, 0)
            );
            assert_eq!(
                partition_substeps(Duration::from_secs(300) + Duration::from_nanos(1), "HPWH")
                    .unwrap(),
                (2, 150_000_000_000, 1)
            );
        }

        #[test]
        fn coarse_step_matches_fine_steps_under_constant_inputs() {
            assert_coarse_matches_fine(
                base_typed_config(),
                &env(21.0),
                Duration::from_secs(3600),
                Duration::from_secs(300),
                "3600 vs 12x300",
            );
            assert_coarse_matches_fine(
                base_typed_config(),
                &env(21.0),
                Duration::from_secs(900),
                Duration::from_secs(300),
                "900 vs 3x300",
            );
            let mut min_on = base_typed_config();
            min_on.min_on_time_s = Some(600.0);
            min_on.initial_tank_temp_c = Some(40.0);
            assert_coarse_matches_fine(
                min_on,
                &env(21.0),
                Duration::from_secs(1000),
                Duration::from_secs(250),
                "1000 vs 4x250 with min-on-time",
            );
        }

        #[test]
        fn coarse_step_duration_averages_curve_telemetry_while_idle() {
            let e = env(21.0);
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(60.0);
            typed.draw_flow_rate_kg_s = Some(40.0 / 3600.0);
            let mut coarse = hpwh(typed.clone(), &e);
            let mut fine = hpwh(typed, &e);
            for eq in [&mut coarse, &mut fine] {
                eq.apply_control(&ControlSignal::DutyCycle {
                    on_fraction: 0.0,
                    period_s: None,
                    component: None,
                })
                .unwrap();
            }

            let mut p = ports();
            coarse.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            let mut cop_weighted_s = 0.0;
            let mut cap_mult_weighted_s = 0.0;
            let mut first_cop = None;
            let mut last_cop = 0.0;
            let mut first_cap_mult = None;
            let mut last_cap_mult = 0.0;
            for _ in 0..12 {
                let mut p = ports();
                fine.step(&e, Duration::from_secs(300), &mut p).unwrap();
                let cop = fine.telemetry().get(tk::COP).unwrap();
                let cap_mult = fine.telemetry().get(tk::CAP_MULT).unwrap();
                cop_weighted_s += cop * 300.0;
                cap_mult_weighted_s += cap_mult * 300.0;
                first_cop.get_or_insert(cop);
                last_cop = cop;
                first_cap_mult.get_or_insert(cap_mult);
                last_cap_mult = cap_mult;
                assert_eq!(fine.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));
            }

            assert_ne!(
                first_cop.unwrap().to_bits(),
                last_cop.to_bits(),
                "the idle draw must move the curve operating point so the average is not vacuous"
            );
            assert_ne!(
                first_cap_mult.unwrap().to_bits(),
                last_cap_mult.to_bits(),
                "the idle draw must move the capacity curve too"
            );
            assert_eq!(
                coarse.telemetry().get(tk::COMPRESSOR_POWER_W),
                Some(0.0),
                "the coarse fixture must remain idle"
            );
            assert!(
                (coarse.telemetry().get(tk::COP).unwrap() - cop_weighted_s / 3600.0).abs() <= 1e-12,
                "idle COP must be averaged over substep durations"
            );
            assert!(
                (coarse.telemetry().get(tk::CAP_MULT).unwrap() - cap_mult_weighted_s / 3600.0)
                    .abs()
                    <= 1e-12,
                "idle capacity multiplier must be averaged over substep durations"
            );
        }

        #[test]
        fn coarse_step_reuses_one_inlet_solve_per_outer_step() {
            use crate::water_heater::siting::inlet_solve_count;

            let e = env(21.0);
            let mut eq = hpwh(base_typed_config(), &e);
            let mut p = ports();

            inlet_solve_count::reset();
            assert_eq!(eq.update_control(&e), OperatingMode::HeatPumpWH);
            assert_eq!(
                inlet_solve_count::get(),
                1,
                "the active control pass resolves the inlet once"
            );

            inlet_solve_count::reset();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert_eq!(
                inlet_solve_count::get(),
                0,
                "all twelve substeps must reuse the control pass's inlet"
            );

            inlet_solve_count::reset();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert_eq!(
                inlet_solve_count::get(),
                1,
                "the next outer step resolves a fresh inlet rather than carrying the cache"
            );
        }

        /// The hoisted bus/ZIP/SHR/wall invariants are applied on every
        /// substep: a partial-availability, voltage-sagged step with a wall
        /// share must still match the equivalent fine steps exactly, and the
        /// half-energized bus must book nonzero switchover-unserved energy.
        #[test]
        fn coarse_step_matches_fine_steps_under_partial_availability_and_voltage_sag() {
            let mut e = env(24.0);
            e.grid.main_energized_fraction = 0.5;
            e.grid.voltage_pu = 0.9;
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(40.0);
            typed.wall_heat_fraction = Some(0.5);
            typed.lost_heat_fraction = Some(0.2);
            let ports = assert_coarse_matches_fine(
                typed,
                &e,
                Duration::from_secs(3600),
                Duration::from_secs(300),
                "partial availability and voltage sag",
            );
            assert!(
                ports.electrical.switchover_unserved_w > 0.0,
                "a half-energized bus must book nonzero switchover-unserved energy; \
                 the scenario would otherwise be inert"
            );
            assert!(
                ports.thermal[0].latent_gain_w.abs() > 0.0,
                "the nonzero SHR fixture must book latent heat"
            );
        }

        #[test]
        fn coarse_step_matches_fine_steps_for_a_large_hourly_draw() {
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(60.0);
            typed.setpoint_c = Some(52.0);
            typed.fixture_delivery_temp_c = Some(80.0);
            typed.draw_flow_rate_kg_s = Some(250.0 / 3600.0);
            assert_coarse_matches_fine(
                typed,
                &env(21.0),
                Duration::from_secs(3600),
                Duration::from_secs(300),
                "large draw 3600 vs 12x300",
            );
        }

        #[test]
        fn coarse_step_engages_the_compressor_mid_hour_without_phantom_backup() {
            let mut e = env(21.0);
            e.weather.mains_temp_c = 12.0;
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(53.0);
            typed.draw_flow_rate_kg_s = Some(40.0 / 3600.0);
            let mut eq = hpwh(typed, &e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();

            let compressor_w = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(-1.0);
            let backup_w = eq
                .telemetry()
                .get(tk::BACKUP_ELEMENT_POWER_W)
                .unwrap_or(-1.0);
            assert!(
                compressor_w > 0.0,
                "the compressor must engage mid-hour once the draw cools the tank; got {compressor_w}"
            );
            assert_eq!(backup_w, 0.0, "no phantom backup may fire; got {backup_w}");
            assert_eq!(eq.telemetry().get(tk::OPERATING_MODE), Some(1.0));
        }

        #[test]
        fn coarse_step_releases_backup_early_in_both_control_modes() {
            for mode in [None, Some("Simultaneous")] {
                let mut typed = base_typed_config();
                typed.initial_tank_temp_c = Some(35.0);
                typed.max_tank_temp_c = Some(60.0);
                typed.element_hp_control_mode = mode.map(str::to_string);
                let e = env(21.0);
                let mut eq = hpwh(typed, &e);
                let mut p = ports();
                eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();

                let backup_w = eq
                    .telemetry()
                    .get(tk::BACKUP_ELEMENT_POWER_W)
                    .unwrap_or(-1.0);
                let backup_j = backup_w * 3600.0;
                let max_node = eq
                    .tank
                    .node_temps()
                    .iter()
                    .copied()
                    .fold(f64::MIN, f64::max);
                assert!(backup_w > 0.0, "backup must engage for {mode:?}");
                assert!(
                    backup_w < 4500.0,
                    "backup must release before the hour ends for {mode:?}; got {backup_w}"
                );
                assert!(
                    !eq.backup_on,
                    "the final substep must be backup-off for {mode:?}"
                );
                assert_eq!(
                    eq.telemetry().get(tk::OPERATING_MODE),
                    Some(if mode.is_some() { 3.0 } else { 2.0 }),
                    "aggregated earlier activity must survive the final-off flag for {mode:?}"
                );
                assert!(
                    backup_j < 16.2e6,
                    "backup energy must stay below a full-hour latch for {mode:?}; got {backup_j} J"
                );
                assert!(
                    max_node <= 52.0 + 2.5,
                    "backup overshoot must stay bounded for {mode:?}; got {max_node}"
                );
                assert!(
                    max_node < 60.0,
                    "the 60 C high limit must not trip for {mode:?}; got {max_node}"
                );
            }
        }

        #[test]
        fn coarse_step_slices_a_large_hourly_draw_with_declining_outlet() {
            let mut e = env(21.0);
            e.weather.mains_temp_c = 12.0;
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(55.0);
            typed.setpoint_c = Some(52.0);
            typed.fixture_delivery_temp_c = Some(60.0);
            typed.draw_flow_rate_kg_s = Some(250.0 / 3600.0);
            let mut eq = hpwh(typed, &e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();

            // Non-truncation is proven bit-for-bit by
            // `coarse_step_matches_fine_steps_for_a_large_hourly_draw`, whose
            // fine reference draws 1/12 of the volume per step. This test
            // observes the resulting physics: the tank cools and the deficit
            // surfaces as unmet load.
            let final_top = eq.tank.node_temps()[0];
            assert!(
                final_top < 55.0,
                "the large draw must cool the tank; top node {final_top}"
            );
            assert!(
                p.fluid[0].mean_supply_temp_c < 55.0,
                "the delivered outlet temperature must decline below its initial 55 C: {}",
                p.fluid[0].mean_supply_temp_c
            );
            let unmet = eq.telemetry().get(tk::UNMET_LOAD_W).unwrap_or(-1.0);
            assert!(
                unmet > 0.0,
                "a draw the heat supply cannot meet must report unmet load; got {unmet}"
            );
        }

        #[test]
        fn coarse_step_operating_mode_and_checkpoint_round_trip() {
            let e = env(21.0);
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(49.0);
            let cfg = equipment_config(typed);
            let mut eq = HeatPumpWH::new(cfg.clone());
            eq.init(&cfg, &e).unwrap();
            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();

            // The compressor runs early and releases before the final substep;
            // the aggregated draw still names the mode the step delivered.
            assert!(!eq.compressor_on, "the fixture must end compressor-off");
            assert!(eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap() > 0.0);
            assert_eq!(eq.telemetry().get(tk::OPERATING_MODE), Some(1.0));
            assert_eq!(
                eq.core_output().state.operating_mode,
                Some(OperatingMode::HeatPumpWH)
            );

            let checkpoint = eq.save_state().unwrap();
            let mut restored = HeatPumpWH::new(cfg.clone());
            restored.init(&cfg, &e).unwrap();
            restored.load_state(&checkpoint).unwrap();
            assert_eq!(
                restored.save_state().unwrap(),
                checkpoint,
                "a coarse-step checkpoint must re-save byte-identically"
            );
            assert_eq!(
                restored.core_output().state.operating_mode,
                eq.core_output().state.operating_mode,
                "the restored core mode must match the stepped mode"
            );
            assert_eq!(
                restored.telemetry().get(tk::OPERATING_MODE),
                eq.telemetry().get(tk::OPERATING_MODE),
                "the restored telemetry mode must match the stepped mode"
            );
            hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
                .expect("a coarse-step core output must satisfy the declared capabilities");
            hares_types::validate_core_contract(
                restored.descriptor(),
                restored.core_output(),
                &mut Vec::new(),
            )
            .expect("a restored coarse-step core output must satisfy the declared capabilities");

            let mut p1 = ports();
            let mut p2 = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p1).unwrap();
            restored
                .step(&e, Duration::from_secs(3600), &mut p2)
                .unwrap();
            assert_same_state(&eq, &restored, "restored coarse step");
            assert_eq!(
                p1.electrical.load_power_w.to_bits(),
                p2.electrical.load_power_w.to_bits(),
                "the next step's electrical power must be bit-identical"
            );
            assert_eq!(
                p1.electrical.reactive_power_var.to_bits(),
                p2.electrical.reactive_power_var.to_bits(),
                "the next step's reactive power must be bit-identical"
            );
            assert_eq!(
                p1.thermal[0].sensible_gain_w.to_bits(),
                p2.thermal[0].sensible_gain_w.to_bits(),
                "the next step's zone heat must be bit-identical"
            );
            for (key, value) in eq.telemetry().iter() {
                assert_eq!(
                    Some(value.to_bits()),
                    restored.telemetry().get(key).map(f64::to_bits),
                    "the next step's {key} telemetry must be bit-identical"
                );
            }

            let mut idle = hpwh(base_typed_config(), &e);
            idle.apply_control(&ControlSignal::DutyCycle {
                on_fraction: 0.0,
                period_s: None,
                component: None,
            })
            .unwrap();
            let mut p = ports();
            idle.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert_eq!(
                idle.core_output().state.operating_mode,
                Some(OperatingMode::On)
            );
            let checkpoint = idle.save_state().unwrap();
            let cfg = equipment_config(base_typed_config());
            let mut restored_idle = HeatPumpWH::new(cfg.clone());
            restored_idle.init(&cfg, &e).unwrap();
            restored_idle.load_state(&checkpoint).unwrap();
            assert_eq!(restored_idle.save_state().unwrap(), checkpoint);
            assert_eq!(
                restored_idle.core_output().state.operating_mode,
                Some(OperatingMode::On),
                "zero duty with a parasitic draw must restore the same resolved idle mode"
            );
        }

        #[test]
        fn coarse_steps_are_allocation_free() {
            for tank_nodes in [1u8, 2, 6, 12] {
                for dt_s in (1..=12u64).map(|substeps| substeps * 300) {
                    let mut typed = base_typed_config();
                    typed.tank_nodes = Some(tank_nodes);
                    typed.initial_tank_temp_c = Some(40.0);
                    let e = env(21.0);
                    let mut eq = hpwh(typed, &e);
                    let mut p = ports();
                    eq.step(&e, Duration::from_secs(dt_s), &mut p).unwrap();
                    let before = hares_types::alloc_count::thread_allocations()
                        .expect("the unit-test allocator is installed");
                    eq.step(&e, Duration::from_secs(dt_s), &mut p).unwrap();
                    let after = hares_types::alloc_count::thread_allocations()
                        .expect("the unit-test allocator is installed");
                    assert_eq!(
                        after,
                        before,
                        "{tank_nodes} nodes at {dt_s} s allocated {} times",
                        after.saturating_sub(before)
                    );
                }
            }
        }

        #[test]
        fn coarse_step_advances_each_schedule_source_once_and_resumes() {
            let mut e = env(21.0);
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(40.0);

            // Init requires a finite weather mains temperature; make it
            // non-finite afterwards so the step reads the mains schedule
            // source, exercising all three cursors.
            let mut eq = hpwh(typed.clone(), &e);
            eq.draw_flow_rate_source = Some(shared_source(&[0.05; 64]));
            eq.mains_temp_c_source = Some(shared_source(&[12.0; 64]));
            eq.appliance_draw_source = Some(shared_source(&[0.01; 64]));
            let mut fine = hpwh(typed.clone(), &e);
            fine.draw_flow_rate_source = Some(shared_source(&[0.05; 64]));
            fine.mains_temp_c_source = Some(shared_source(&[12.0; 64]));
            fine.appliance_draw_source = Some(shared_source(&[0.01; 64]));
            let mut restored = hpwh(typed, &e);
            restored.draw_flow_rate_source = Some(shared_source(&[0.05; 64]));
            restored.mains_temp_c_source = Some(shared_source(&[12.0; 64]));
            restored.appliance_draw_source = Some(shared_source(&[0.01; 64]));
            e.weather.mains_temp_c = f64::NAN;

            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert_eq!(
                cursor_of(&eq.draw_flow_rate_source),
                1,
                "the fixture-draw source must advance once per outer step"
            );
            assert_eq!(
                cursor_of(&eq.mains_temp_c_source),
                1,
                "the mains-temperature source must advance once per outer step"
            );
            assert_eq!(
                cursor_of(&eq.appliance_draw_source),
                1,
                "the appliance-draw source must advance once per outer step"
            );

            // The same interval as twelve fine steps advances each cursor once
            // per step: the coarse path must not advance it per substep.
            let mut pf = ports();
            for _ in 0..12 {
                fine.step(&e, Duration::from_secs(300), &mut pf).unwrap();
            }
            assert_eq!(cursor_of(&fine.draw_flow_rate_source), 12);
            assert_eq!(cursor_of(&fine.mains_temp_c_source), 12);
            assert_eq!(cursor_of(&fine.appliance_draw_source), 12);

            // A checkpoint resumes the cursor where the saved run left it.
            let checkpoint = eq.save_state().unwrap();
            restored.load_state(&checkpoint).unwrap();
            assert_eq!(cursor_of(&restored.draw_flow_rate_source), 1);
            assert_eq!(cursor_of(&restored.mains_temp_c_source), 1);
            assert_eq!(cursor_of(&restored.appliance_draw_source), 1);
            let mut pr = ports();
            restored
                .step(&e, Duration::from_secs(3600), &mut pr)
                .unwrap();
            assert_eq!(
                cursor_of(&restored.draw_flow_rate_source),
                2,
                "the restored cursor must continue from the checkpoint"
            );
            assert_eq!(cursor_of(&restored.mains_temp_c_source), 2);
            assert_eq!(cursor_of(&restored.appliance_draw_source), 2);
        }

        #[test]
        fn coarse_step_enforces_min_cycle_times_across_fractional_substeps() {
            let e = env(21.0);
            let dt = Duration::from_secs(601);

            let mut off_typed = base_typed_config();
            off_typed.min_off_time_s = Some(400.0);
            off_typed.hp_only_mode = Some(true);
            let mut off = hpwh(off_typed, &e);
            off.compressor_off_since_s = Some(0.0);
            let mut p = ports();
            off.step(&e, dt, &mut p).unwrap();
            assert!(
                off.compressor_on,
                "the third substep must restart the compressor"
            );
            assert!(off.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap() > 0.0);
            assert!(
                (off.compressor_on_since_s.unwrap() - 200.333_333_333).abs() < 1e-6,
                "only the third 200.333... s substep may run: {:?}",
                off.compressor_on_since_s
            );

            let mut on_typed = base_typed_config();
            on_typed.initial_tank_temp_c = Some(60.0);
            on_typed.min_on_time_s = Some(500.0);
            on_typed.hp_only_mode = Some(true);
            let mut on = hpwh(on_typed, &e);
            on.compressor_on = true;
            on.compressor_on_since_s = Some(100.0);
            let mut p = ports();
            on.step(&e, dt, &mut p).unwrap();
            assert!(
                !on.compressor_on,
                "the third substep must release the compressor"
            );
            assert!(on.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap() > 0.0);
            assert!(
                (on.compressor_off_since_s.unwrap() - 200.333_333_333).abs() < 1e-6,
                "only the third 200.333... s substep may be off: {:?}",
                on.compressor_off_since_s
            );
        }

        #[test]
        fn coarse_step_clamps_cop_telemetry_without_clamping_zone_extraction() {
            let e = env(24.0);
            let mut typed = base_typed_config();
            typed.cop = Some(100.0);
            typed.cop_biquadratic_coeffs = Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            typed.setpoint_c = Some(85.0);
            typed.backup_element_power_w = Some(0.0);
            let mut eq = hpwh(typed, &e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();

            let compressor_w = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap();
            let extraction_w = eq.telemetry().get(tk::ZONE_HEAT_EXTRACTION_W).unwrap();
            assert!(
                compressor_w > 0.0,
                "the high-COP fixture must heat all hour"
            );
            assert!(
                eq.compressor_on,
                "the high-COP fixture must still be heating"
            );
            assert_eq!(eq.telemetry().get(tk::COP), Some(8.0));
            assert!(
                (extraction_w - compressor_w * 99.0).abs() <= 1e-6,
                "raw COP 100 must conserve unclamped zone extraction: \
                 {extraction_w} vs {}",
                compressor_w * 99.0
            );
            assert!(
                extraction_w > compressor_w * 7.0,
                "the conservation channel must exceed what clamped COP 8 could explain"
            );
        }

        #[test]
        fn coarse_step_advances_the_dr_countdown_once_per_outer_step() {
            let e = env(21.0);
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(40.0);
            let mut eq = hpwh(typed, &e);
            eq.apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::GridEmergency,
                duration_s: Some(240.0),
            })
            .unwrap();
            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            let draw_w = p.electrical.net_active_w();
            assert!(
                draw_w <= 2.0,
                "a 240 s GridEmergency in a 3600 s step must hold the unit at parasitic \
                 standby for the whole step, got {draw_w} W"
            );
            assert!(
                eq.dr_duration_remaining_s.is_none(),
                "the DR countdown must clear after one outer step"
            );
        }

        #[test]
        fn coarse_step_applies_a_load_fraction_once_and_resets_it() {
            let e = env(21.0);
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(40.0);

            // A persistent compressor duty of 0.5 is the exact reference for
            // a transient whole-unit load fraction held across every substep.
            let mut expected = hpwh(typed.clone(), &e);
            expected
                .apply_signal(&ControlSignal::DutyCycle {
                    on_fraction: 0.5,
                    period_s: None,
                    component: Some(DutyCycleComponent::Compressor),
                })
                .unwrap();
            let mut reduced = hpwh(typed, &e);
            reduced
                .apply_signal(&ControlSignal::LoadFraction { fraction: 0.5 })
                .unwrap();

            let mut p_expected = ports();
            let mut p_reduced = ports();
            expected
                .step(&e, Duration::from_secs(3600), &mut p_expected)
                .unwrap();
            reduced
                .step(&e, Duration::from_secs(3600), &mut p_reduced)
                .unwrap();

            assert!(
                expected.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap() > 0.0,
                "the half-duty reference must heat"
            );
            assert_same_state(
                &reduced,
                &expected,
                "load fraction held across all twelve substeps",
            );
            assert_eq!(
                reduced
                    .telemetry()
                    .get(tk::COMPRESSOR_POWER_W)
                    .map(f64::to_bits),
                expected
                    .telemetry()
                    .get(tk::COMPRESSOR_POWER_W)
                    .map(f64::to_bits),
                "the outer compressor average must include the fraction in every substep"
            );
            assert_eq!(
                p_reduced.electrical.load_power_w.to_bits(),
                p_expected.electrical.load_power_w.to_bits(),
                "the outer electrical average must include the fraction in every substep"
            );
            assert_eq!(
                reduced.ctrl_load_fraction, 1.0,
                "the transient load fraction must reset after one outer step"
            );
        }

        #[test]
        fn coarse_step_honours_thermal_setpoint() {
            let e = env(21.0);
            let mut idle_typed = base_typed_config();
            idle_typed.initial_tank_temp_c = Some(53.0);
            let mut idle = hpwh(idle_typed.clone(), &e);
            let mut p = ports();
            idle.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert_eq!(idle.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));

            let mut raised = hpwh(idle_typed, &e);
            raised
                .apply_control(&ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(60.0),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                })
                .unwrap();
            let mut p = ports();
            raised.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert!(raised.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap() > 0.0);
        }

        #[test]
        fn coarse_step_honours_power_limit_and_resets_it() {
            let e = env(21.0);
            let mut full = hpwh(base_typed_config(), &e);
            let mut limited = hpwh(base_typed_config(), &e);
            limited
                .apply_control(&ControlSignal::PowerLimit {
                    max_power_w: 2_850.0,
                    ramp_rate_w_per_s: None,
                })
                .unwrap();
            let mut p_full = ports();
            let mut p_limited = ports();
            full.step(&e, Duration::from_secs(3600), &mut p_full)
                .unwrap();
            limited
                .step(&e, Duration::from_secs(3600), &mut p_limited)
                .unwrap();
            assert!(
                limited.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap()
                    < full.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap()
            );
            assert_eq!(limited.ctrl_load_fraction, 1.0);
        }

        #[test]
        fn coarse_step_grid_outage_blocks_all_electric_heat() {
            let e = env(21.0);
            let mut outage = hpwh(base_typed_config(), &e);
            let mut outage_env = e.clone();
            outage_env.grid.voltage_pu = 0.0;
            let mut p = ports();
            outage
                .step(&outage_env, Duration::from_secs(3600), &mut p)
                .unwrap();
            assert_eq!(p.electrical.net_active_w(), 0.0);
            assert_eq!(outage.telemetry().get(tk::COMPRESSOR_POWER_W), Some(0.0));
            assert_eq!(
                outage.telemetry().get(tk::BACKUP_ELEMENT_POWER_W),
                Some(0.0)
            );
        }

        #[test]
        fn coarse_step_rejects_power_setpoint_capability() {
            let e = env(21.0);
            let mut rejected = hpwh(base_typed_config(), &e);
            let err = rejected
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 1_000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .expect_err("HPWH must reject an unsupported direct power setpoint");
            assert!(err.to_string().contains("POWER_SETPOINT"), "{err}");
        }

        #[test]
        fn single_substep_clamps_a_draw_above_one_tank_volume() {
            let mut e = env(21.0);
            e.weather.mains_temp_c = 12.0;
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(55.0);
            typed.fixture_delivery_temp_c = Some(60.0);
            // About 250 L requested against the roughly 189 L tank. With heat
            // disabled, a full-tank-volume draw leaves only mains water.
            typed.draw_flow_rate_kg_s = Some(250.0 / 300.0);
            let mut eq = hpwh(typed, &e);
            eq.apply_control(&ControlSignal::DutyCycle {
                on_fraction: 0.0,
                period_s: None,
                component: None,
            })
            .unwrap();
            let mut p = ports();
            eq.step(&e, Duration::from_secs(300), &mut p).unwrap();
            assert!(
                eq.tank.node_temps().iter().all(|&temp| temp == 12.0),
                "the single-substep draw must clamp to one tank volume: {:?}",
                eq.tank.node_temps()
            );
        }

        #[test]
        fn coarse_step_respects_hp_only_mode_override_and_a_zero_capacity_backup() {
            let e = env(21.0);

            // hp_only_mode suppresses the element even under Simultaneous.
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(35.0);
            typed.hp_only_mode = Some(true);
            typed.element_hp_control_mode = Some("Simultaneous".to_string());
            let mut eq = hpwh(typed, &e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert_eq!(
                eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W),
                Some(0.0),
                "hp_only_mode must suppress the element across substeps"
            );

            // Both backup-only override spellings drive the element.
            for mode in [OperatingMode::BackupElement, OperatingMode::HeatingER] {
                let mut typed = base_typed_config();
                typed.initial_tank_temp_c = Some(40.0);
                let mut eq = hpwh(typed, &e);
                eq.apply_signal(&ControlSignal::ModeOverride { mode })
                    .unwrap();
                let mut p = ports();
                eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
                assert!(
                    eq.telemetry()
                        .get(tk::BACKUP_ELEMENT_POWER_W)
                        .unwrap_or(0.0)
                        > 0.0,
                    "{mode:?} must run the element"
                );
            }

            // A zero-capacity backup never enters BackupElement mode.
            let mut typed = base_typed_config();
            typed.initial_tank_temp_c = Some(20.0);
            typed.backup_element_power_w = Some(0.0);
            typed.backup_enable_offset_c = Some(20.0);
            let mut eq = hpwh(typed, &e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            assert_eq!(
                eq.telemetry().get(tk::BACKUP_ELEMENT_POWER_W),
                Some(0.0),
                "a backup-less unit must not enter BackupElement mode"
            );
        }
    }
}

#[cfg(test)]
mod mutual_exclusion_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, GridState, OperatingMode, PortSlots, ThermalAccumulator,
        WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::{ElementHpControlMode, HeatPumpWH};
    use crate::water_heater::heat_pump_wh::tests::{base_typed_config, equipment_config};
    use crate::{Equipment, EquipmentConfig};

    fn env_state() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 24.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                ..Default::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// Config: tank at 40°C (below setpoint 52°C, so call for heat active),
    /// backup_enable_offset is large so backup only triggers well below setpoint.
    fn base_config(mode: &str) -> EquipmentConfig {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(40.0);
        typed.backup_enable_offset_c = Some(20.0);
        typed.element_hp_control_mode = (!mode.is_empty()).then(|| mode.to_string());
        equipment_config(typed)
    }

    /// Config where tank is very cold so backup threshold is also triggered.
    fn very_cold_config(mode: &str) -> EquipmentConfig {
        let mut typed = base_typed_config();
        // Tank starts so cold that control_temp <= setpoint - backup_enable_offset.
        typed.initial_tank_temp_c = Some(20.0);
        typed.backup_enable_offset_c = Some(8.0);
        typed.element_hp_control_mode = (!mode.is_empty()).then(|| mode.to_string());
        equipment_config(typed)
    }

    fn ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            electrical: Default::default(),
            fuel: Default::default(),
            fluid: vec![hares_types::FluidAccumulator::new(
                hares_types::LoopId(1),
                hares_types::FluidType::Water,
            )],
            custom: vec![],
            humidity: vec![],
            electrical_sub_buses: Vec::new(),
        }
    }

    /// Setpoint and deadband shared by the transition-table tests. With the
    /// 13 C default offset the backup threshold is 39.0 C and the compressor
    /// cut-in is 50.0 C, giving the HP-only band (39.0 C, 50.0 C).
    const SETPOINT_C: f64 = 52.0;
    const DEADBAND_C: f64 = 2.0;
    const BACKUP_OFFSET_C: f64 = 13.0;
    const BACKUP_THRESHOLD_C: f64 = SETPOINT_C - BACKUP_OFFSET_C;

    /// A MutuallyExclusive config with the given compressor timers and backup
    /// enablement. Tank temperature is set per test after `init`.
    fn control_config(
        min_on_time_s: f64,
        min_off_time_s: f64,
        hp_only_mode: bool,
    ) -> EquipmentConfig {
        let mut typed = base_typed_config();
        typed.setpoint_c = Some(SETPOINT_C);
        typed.deadband_c = Some(DEADBAND_C);
        typed.backup_enable_offset_c = Some(BACKUP_OFFSET_C);
        typed.min_on_time_s = Some(min_on_time_s);
        typed.min_off_time_s = Some(min_off_time_s);
        typed.hp_only_mode = Some(hp_only_mode);
        equipment_config(typed)
    }

    /// A heater at a uniform tank temperature with the compressor/backup state
    /// and timer readings forced to the given values, ready for one
    /// `update_control` call.
    fn heater_in_state(
        cfg: &EquipmentConfig,
        tank_temp_c: f64,
        compressor_on: bool,
        backup_on: bool,
        on_since_s: Option<f64>,
        off_since_s: Option<f64>,
    ) -> HeatPumpWH {
        let mut wh = HeatPumpWH::new(cfg.clone());
        wh.init(cfg, &env_state()).unwrap();
        for node in wh.tank.node_temps_mut() {
            *node = tank_temp_c;
        }
        wh.compressor_on = compressor_on;
        wh.backup_on = backup_on;
        wh.compressor_on_since_s = on_since_s;
        wh.compressor_off_since_s = off_since_s;
        wh
    }

    /// MutuallyExclusive: from rest, a tank at or below the backup threshold
    /// starts the backup element directly, while one in the compressor-only
    /// band above the threshold starts the compressor.
    #[test]
    fn mutually_exclusive_selects_backup_below_threshold_and_compressor_above() {
        let cfg = control_config(0.0, 0.0, false);

        // The threshold comparison is inclusive.
        for tank_c in [BACKUP_THRESHOLD_C, 30.0] {
            let mut wh = heater_in_state(&cfg, tank_c, false, false, None, None);
            let mode = wh.update_control(&env_state());
            assert!(
                wh.backup_on && !wh.compressor_on,
                "tank at {tank_c} C (<= {BACKUP_THRESHOLD_C} C) must start backup directly"
            );
            assert_eq!(mode, OperatingMode::BackupElement, "tank at {tank_c} C");
        }

        for tank_c in [
            BACKUP_THRESHOLD_C + 0.1,
            45.0,
            SETPOINT_C - DEADBAND_C - 0.1,
        ] {
            let mut wh = heater_in_state(&cfg, tank_c, false, false, None, None);
            let mode = wh.update_control(&env_state());
            assert!(
                wh.compressor_on && !wh.backup_on,
                "tank at {tank_c} C must run the compressor only"
            );
            assert_eq!(mode, OperatingMode::HeatPumpWH, "tank at {tank_c} C");
        }
    }

    /// With both offset and deadband left at their defaults, the 13 C backup
    /// threshold sits below the normal compressor cut-in rather than making
    /// every ordinary heating cycle a backup cycle.
    #[test]
    fn mutually_exclusive_default_offset_preserves_the_normal_heat_pump_band() {
        let mut typed = base_typed_config();
        typed.setpoint_c = Some(SETPOINT_C);
        typed.deadband_c = None;
        typed.backup_enable_offset_c = None;
        typed.min_on_time_s = Some(0.0);
        typed.min_off_time_s = Some(0.0);
        let cfg = equipment_config(typed);
        let compressor_cut_in_c = SETPOINT_C - 8.166_666_667;

        for (tank_c, expected) in [
            (SETPOINT_C - 13.0, OperatingMode::BackupElement),
            (SETPOINT_C - 13.0 + 0.1, OperatingMode::HeatPumpWH),
            (compressor_cut_in_c - 0.1, OperatingMode::HeatPumpWH),
            (compressor_cut_in_c, OperatingMode::Off),
        ] {
            let mut wh = heater_in_state(&cfg, tank_c, false, false, None, None);
            assert_eq!(
                wh.update_control(&env_state()),
                expected,
                "default control at {tank_c} C"
            );
        }
    }

    /// MutuallyExclusive: starting the compressor from rest honours the
    /// minimum off-time, and backup still starts directly below the threshold.
    #[test]
    fn mutually_exclusive_compressor_start_respects_min_off_time() {
        let cfg = control_config(0.0, 120.0, false);

        let mut wh = heater_in_state(&cfg, 45.0, false, false, None, Some(60.0));
        assert_eq!(wh.update_control(&env_state()), OperatingMode::Off);
        assert!(
            !wh.compressor_on,
            "compressor must wait out the minimum off-time"
        );

        let mut wh = heater_in_state(&cfg, 45.0, false, false, None, Some(120.0));
        assert_eq!(wh.update_control(&env_state()), OperatingMode::HeatPumpWH);
        assert!(
            wh.compressor_on,
            "compressor starts once the minimum off-time elapses"
        );

        let mut wh = heater_in_state(&cfg, BACKUP_THRESHOLD_C, false, false, None, Some(60.0));
        assert_eq!(
            wh.update_control(&env_state()),
            OperatingMode::BackupElement
        );
        assert!(
            wh.backup_on && !wh.compressor_on,
            "backup starts directly even while compressor restart is locked out"
        );
    }

    /// MutuallyExclusive: a running compressor holds through its minimum
    /// on-time, then hands over to backup once the tank is at or below the
    /// threshold.
    #[test]
    fn mutually_exclusive_compressor_hands_over_to_backup_after_min_on_time() {
        let cfg = control_config(120.0, 0.0, false);
        let tank_c = BACKUP_THRESHOLD_C - 2.0;

        let mut wh = heater_in_state(&cfg, tank_c, true, false, Some(60.0), None);
        let mode = wh.update_control(&env_state());
        assert!(
            wh.compressor_on && !wh.backup_on,
            "compressor must hold until its minimum on-time elapses"
        );
        assert_eq!(mode, OperatingMode::HeatPumpWH);

        let mut wh = heater_in_state(&cfg, tank_c, true, false, Some(120.0), None);
        let mode = wh.update_control(&env_state());
        assert!(
            !wh.compressor_on && wh.backup_on,
            "compressor must hand over to backup once the minimum on-time elapses"
        );
        assert_eq!(mode, OperatingMode::BackupElement);
    }

    /// MutuallyExclusive: a running backup element latches to the setpoint,
    /// staying on across the whole band above the threshold until the call for
    /// heat clears, and never yields to the compressor.
    #[test]
    fn mutually_exclusive_backup_latches_to_setpoint() {
        let cfg = control_config(0.0, 0.0, false);

        for tank_c in [BACKUP_THRESHOLD_C, 45.0, SETPOINT_C - 0.1] {
            let mut wh = heater_in_state(&cfg, tank_c, false, true, None, None);
            let mode = wh.update_control(&env_state());
            assert!(
                wh.backup_on && !wh.compressor_on,
                "backup must stay latched at {tank_c} C until the setpoint is reached"
            );
            assert_eq!(mode, OperatingMode::BackupElement, "tank at {tank_c} C");
        }

        let mut wh = heater_in_state(&cfg, SETPOINT_C, false, true, None, None);
        assert_eq!(wh.update_control(&env_state()), OperatingMode::Off);
        assert!(
            !wh.backup_on,
            "backup must release once the setpoint is reached"
        );
    }

    /// MutuallyExclusive: hp_only_mode suppresses backup at the threshold, so
    /// a cold tank runs the compressor instead of the element.
    #[test]
    fn mutually_exclusive_hp_only_mode_runs_compressor_not_backup() {
        let cfg = control_config(0.0, 0.0, true);
        let mut wh = heater_in_state(&cfg, BACKUP_THRESHOLD_C - 1.0, false, false, None, None);
        let mode = wh.update_control(&env_state());
        assert!(
            wh.compressor_on && !wh.backup_on,
            "hp_only_mode must start the compressor, not the backup element"
        );
        assert_eq!(mode, OperatingMode::HeatPumpWH);
    }

    /// MutuallyExclusive: hp_only_mode suppresses backup in ambient range, but
    /// an ambient lockout (compressor unavailable) still runs an available
    /// backup element, matching OCHRE and OpenStudio-HPXML.
    #[test]
    fn mutually_exclusive_hp_only_mode_allows_backup_on_ambient_lockout() {
        let mut typed = base_typed_config();
        typed.setpoint_c = Some(SETPOINT_C);
        typed.deadband_c = Some(DEADBAND_C);
        typed.backup_enable_offset_c = Some(BACKUP_OFFSET_C);
        typed.min_on_time_s = Some(0.0);
        typed.min_off_time_s = Some(0.0);
        typed.hp_only_mode = Some(true);
        // Above every ambient the fixture can present: the compressor locks out.
        typed.min_ambient_temp_c = Some(40.0);
        let cfg = equipment_config(typed);

        let mut wh = heater_in_state(&cfg, BACKUP_THRESHOLD_C - 1.0, false, false, None, None);
        let mode = wh.update_control(&env_state());
        assert!(
            wh.backup_on && !wh.compressor_on,
            "ambient lockout must run the backup element even in hp_only_mode"
        );
        assert_eq!(mode, OperatingMode::BackupElement);
    }

    /// A unit without a backup element (`backup_element_power_w == 0.0`) never
    /// enters phantom BackupElement mode: an in-range call, an explicit backup
    /// override and an ambient lockout all keep the element off.
    #[test]
    fn absent_backup_element_never_enters_backup_mode() {
        let assert_step_has_no_backup = |wh: &mut HeatPumpWH| {
            let mut p = ports();
            wh.step(&env_state(), Duration::from_secs(60), &mut p)
                .unwrap();
            assert!(!wh.backup_on, "the stepped backup element must stay off");
            assert_eq!(
                wh.telemetry().get(tk::BACKUP_ELEMENT_POWER_W),
                Some(0.0),
                "a backup-less unit must report zero backup power"
            );
            assert_ne!(
                wh.core_output().state.operating_mode,
                Some(OperatingMode::BackupElement),
                "the stepped core mode must not conjure a backup element"
            );
        };

        let mut typed = base_typed_config();
        typed.setpoint_c = Some(SETPOINT_C);
        typed.deadband_c = Some(DEADBAND_C);
        typed.backup_enable_offset_c = Some(BACKUP_OFFSET_C);
        typed.min_on_time_s = Some(0.0);
        typed.min_off_time_s = Some(0.0);
        typed.backup_element_power_w = Some(0.0);
        let cfg = equipment_config(typed);

        // An in-range call at the backup threshold must run the compressor only.
        let mut wh = heater_in_state(&cfg, BACKUP_THRESHOLD_C - 1.0, false, false, None, None);
        let mode = wh.update_control(&env_state());
        assert!(
            !wh.backup_on,
            "a backup-less unit must never run the backup element"
        );
        assert_eq!(mode, OperatingMode::HeatPumpWH);
        assert_step_has_no_backup(&mut wh);

        // An explicit BackupElement override is denied as well.
        let mut wh = heater_in_state(&cfg, 45.0, false, false, None, None);
        wh.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::BackupElement,
        })
        .unwrap();
        assert_eq!(wh.update_control(&env_state()), OperatingMode::Off);
        assert!(!wh.backup_on);
        assert_step_has_no_backup(&mut wh);

        // Ambient lockout must not conjure a phantom backup element.
        let mut lockout_typed = base_typed_config();
        lockout_typed.setpoint_c = Some(SETPOINT_C);
        lockout_typed.deadband_c = Some(DEADBAND_C);
        lockout_typed.backup_enable_offset_c = Some(BACKUP_OFFSET_C);
        lockout_typed.min_ambient_temp_c = Some(40.0);
        lockout_typed.backup_element_power_w = Some(0.0);
        let lockout_cfg = equipment_config(lockout_typed);
        let mut wh = heater_in_state(
            &lockout_cfg,
            BACKUP_THRESHOLD_C - 1.0,
            false,
            false,
            None,
            None,
        );
        let mode = wh.update_control(&env_state());
        assert!(
            !wh.backup_on,
            "ambient lockout must not run an absent backup element"
        );
        assert_eq!(mode, OperatingMode::Off);
        assert_step_has_no_backup(&mut wh);
    }

    /// Releasing the combined override resolves to one element, preferring
    /// backup when the tank is at or below the threshold.
    #[test]
    fn mutually_exclusive_override_release_resolves_both_on_to_one_element() {
        let cfg = control_config(0.0, 0.0, false);

        for (tank_c, expected_mode, expected_state) in [
            (45.0, OperatingMode::HeatPumpWH, (true, false)),
            (
                BACKUP_THRESHOLD_C - 1.0,
                OperatingMode::BackupElement,
                (false, true),
            ),
        ] {
            let mut wh = heater_in_state(&cfg, tank_c, false, false, None, None);
            wh.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::HeatingHPAndER,
            })
            .unwrap();
            assert_eq!(
                wh.update_control(&env_state()),
                OperatingMode::HeatingHPAndER
            );
            assert!(wh.compressor_on && wh.backup_on);

            wh.apply_control(&ControlSignal::ModeOverrideRelease)
                .unwrap();
            assert_eq!(wh.update_control(&env_state()), expected_mode);
            assert_eq!(
                (wh.compressor_on, wh.backup_on),
                expected_state,
                "override release at {tank_c} C"
            );
        }
    }

    /// MutuallyExclusive: repeated `update_control` calls with unchanged
    /// external inputs settle on the same (compressor, backup, mode) result
    /// for every reachable transition-table arm and boundary state.
    #[test]
    fn mutually_exclusive_is_idempotent_across_repeated_control_calls() {
        // (tank C, compressor_on, backup_on, on_since_s, off_since_s, min_on, min_off, hp_only)
        let cases = [
            // (false, false)
            (
                BACKUP_THRESHOLD_C,
                false,
                false,
                None,
                None,
                0.0,
                0.0,
                false,
            ),
            (45.0, false, false, None, None, 0.0, 0.0, false),
            (45.0, false, false, None, Some(60.0), 0.0, 120.0, false),
            (SETPOINT_C - 1.0, false, false, None, None, 0.0, 0.0, false),
            (SETPOINT_C, false, false, None, None, 0.0, 0.0, false),
            (30.0, false, false, None, None, 0.0, 0.0, true),
            // (true, false)
            (
                BACKUP_THRESHOLD_C - 1.0,
                true,
                false,
                Some(60.0),
                None,
                120.0,
                0.0,
                false,
            ),
            (
                BACKUP_THRESHOLD_C - 1.0,
                true,
                false,
                Some(120.0),
                None,
                120.0,
                0.0,
                false,
            ),
            (45.0, true, false, Some(60.0), None, 120.0, 0.0, false),
            (SETPOINT_C, true, false, Some(60.0), None, 120.0, 0.0, false),
            // (false, true)
            (45.0, false, true, None, None, 0.0, 0.0, false),
            (SETPOINT_C - 0.1, false, true, None, None, 0.0, 0.0, false),
            (SETPOINT_C, false, true, None, None, 0.0, 0.0, false),
            // (true, true)
            (45.0, true, true, None, None, 0.0, 0.0, false),
            (
                BACKUP_THRESHOLD_C - 1.0,
                true,
                true,
                None,
                None,
                0.0,
                0.0,
                false,
            ),
        ];

        for (tank_c, compressor_on, backup_on, on_since, off_since, min_on, min_off, hp_only) in
            cases
        {
            let cfg = control_config(min_on, min_off, hp_only);
            let mut wh =
                heater_in_state(&cfg, tank_c, compressor_on, backup_on, on_since, off_since);
            let first = wh.update_control(&env_state());
            let settled = (wh.compressor_on, wh.backup_on);
            for call in 2..=3 {
                let mode = wh.update_control(&env_state());
                assert_eq!(
                    (wh.compressor_on, wh.backup_on),
                    settled,
                    "call {call} changed the element state for tank={tank_c}, \
                     start=({compressor_on}, {backup_on}), min_on={min_on}, \
                     min_off={min_off}, hp_only={hp_only}"
                );
                assert_eq!(
                    mode, first,
                    "call {call} changed the operating mode for tank={tank_c}, \
                     start=({compressor_on}, {backup_on}), min_on={min_on}, \
                     min_off={min_off}, hp_only={hp_only}"
                );
            }
        }
    }

    /// Simultaneous: both compressor and backup can run when conditions are met.
    #[test]
    fn simultaneous_both_can_run_when_conditions_met() {
        let cfg = very_cold_config("Simultaneous");
        let mut wh = HeatPumpWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();

        wh.compressor_on = false;
        wh.backup_on = false;

        let mode = wh.update_control(&env_state());
        assert!(wh.compressor_on, "compressor must run in Simultaneous mode");
        assert!(
            wh.backup_on,
            "backup must also run when temp is below backup threshold in Simultaneous mode"
        );
        assert_eq!(mode, OperatingMode::HeatingHPAndER);
    }

    /// Out-of-domain control values must be rejected, not silently clamped
    /// or accepted, on the unchecked path (see the test body for the class).
    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        // The arm silently clamps an out-of-domain LoadFraction into [0, 1]
        // and accepts any finite setpoint: the DutyCycle arm in this same
        // file rejects out-of-domain values, and the central validator
        // rejects both signals on the checked path, so the same garbage must
        // not silently become a different constraint here.
        let cfg = base_config("MutuallyExclusive");
        let mut wh = HeatPumpWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();

        for bad in [5.0, -0.5, f64::NAN] {
            let err = wh
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }

        for bad_setpoint in [5000.0, f64::NAN] {
            let err = wh
                .apply_control_unchecked(&ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(bad_setpoint),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                })
                .expect_err("out-of-domain setpoint must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("setpoint"),
                "error must name the field for {bad_setpoint}, got {err:?}"
            );
        }
    }

    /// Both backup-only override spellings select the element without the
    /// compressor, while hp_only_mode still denies the requested element.
    #[test]
    fn mode_override_backup_element_respects_backup_enablement() {
        for override_mode in [OperatingMode::BackupElement, OperatingMode::HeatingER] {
            let cfg = control_config(0.0, 0.0, false);
            let mut wh = heater_in_state(&cfg, 45.0, false, false, None, None);
            wh.apply_control(&ControlSignal::ModeOverride {
                mode: override_mode,
            })
            .unwrap();
            assert_eq!(
                wh.update_control(&env_state()),
                OperatingMode::BackupElement
            );
            assert!(
                wh.backup_on && !wh.compressor_on,
                "{override_mode:?} must run only the backup element"
            );
        }

        let cfg = control_config(0.0, 0.0, true);
        let mut wh = heater_in_state(&cfg, 45.0, false, false, None, None);
        wh.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::BackupElement,
        })
        .unwrap();
        assert_eq!(wh.update_control(&env_state()), OperatingMode::Off);
        assert!(!wh.backup_on && !wh.compressor_on);
    }

    /// ModeOverride::HeatingHPAndER forces both on, overriding mutual exclusion.
    #[test]
    fn mode_override_heating_hp_and_er_overrides_mutual_exclusion() {
        let cfg = base_config("MutuallyExclusive");
        let mut wh = HeatPumpWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();
        wh.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();

        let mode = wh.update_control(&env_state());
        assert!(
            wh.compressor_on,
            "compressor must be on with HeatingHPAndER override"
        );
        assert!(
            wh.backup_on,
            "backup must be on with HeatingHPAndER override"
        );
        assert_eq!(mode, OperatingMode::HeatingHPAndER);
    }

    /// ModeOverride::HeatingHP forces compressor only, backup stays off.
    #[test]
    fn mode_override_heating_hp_respects_hp_only_command() {
        let cfg = very_cold_config("MutuallyExclusive");
        let mut wh = HeatPumpWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();
        wh.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHP,
        })
        .unwrap();

        let mode = wh.update_control(&env_state());
        assert!(
            wh.compressor_on,
            "compressor must be on with HeatingHP override"
        );
        assert!(!wh.backup_on, "backup must be off with HeatingHP override");
        assert_eq!(mode, OperatingMode::HeatPumpWH);
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the water heater back to its own thermostat.
    #[test]
    fn mode_release_returns_the_wh_to_its_own_thermostat() {
        let cfg = base_config("MutuallyExclusive");
        let mut wh = HeatPumpWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();

        wh.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        assert_eq!(wh.update_control(&env_state()), OperatingMode::Off);
        assert!(
            !wh.compressor_on,
            "the forced-off WH must not run its compressor"
        );

        wh.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        let mode = wh.update_control(&env_state());
        assert_ne!(
            mode,
            OperatingMode::Off,
            "the release must return the WH to its own thermostat"
        );
        assert!(
            wh.compressor_on,
            "tank at 40°C is below the 52°C setpoint: the HP must fire again"
        );
    }

    /// Verify state round-trip preserves the element_hp_control field.
    #[test]
    fn state_round_trip_preserves_element_hp_control() {
        for (mode_str, expected_mode) in [
            ("MutuallyExclusive", ElementHpControlMode::MutuallyExclusive),
            ("Simultaneous", ElementHpControlMode::Simultaneous),
        ] {
            let cfg = base_config(mode_str);
            let mut wh = HeatPumpWH::new(cfg.clone());
            wh.init(&cfg, &env_state()).unwrap();

            let mut p = ports();
            wh.step(&env_state(), Duration::from_secs(60), &mut p)
                .unwrap();
            let saved = wh.save_state().unwrap();

            let mut restored = HeatPumpWH::new(cfg.clone());
            restored.init(&cfg, &env_state()).unwrap();
            restored.load_state(&saved).unwrap();

            assert_eq!(
                restored.element_hp_control, expected_mode,
                "element_hp_control must survive save/load round-trip ({mode_str})"
            );
        }
    }

    #[test]
    fn state_round_trip_preserves_dr_state() {
        use hares_types::{ControlSignal, DRLevel};

        let cfg = base_config("");
        let mut wh = HeatPumpWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();

        wh.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: Some(300.0),
        })
        .unwrap();

        let saved = wh.save_state().unwrap();

        let mut restored = HeatPumpWH::new(cfg.clone());
        restored.init(&cfg, &env_state()).unwrap();
        restored.load_state(&saved).unwrap();

        assert_eq!(
            restored.dr_level,
            DRLevel::Critical,
            "dr_level must survive save/load"
        );
        assert!(
            restored.dr_setpoint_offset_c < 0.0,
            "dr_setpoint_offset_c must be negative after Critical DR (got {})",
            restored.dr_setpoint_offset_c
        );
        assert_eq!(
            restored.dr_duration_remaining_s,
            Some(300.0),
            "dr_duration_remaining_s must survive save/load"
        );
        assert!(
            restored.dr_load_fraction < 1.0,
            "dr_load_fraction must be < 1.0 after Critical DR (got {})",
            restored.dr_load_fraction
        );
    }
}

#[cfg(test)]
mod dr_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, DRLevel, EnvironmentState, GridState, OperatingMode, PortSlots,
        ThermalAccumulator, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::HeatPumpWH;
    use crate::water_heater::heat_pump_wh::tests::{base_typed_config, equipment_config};
    use crate::{Equipment, EquipmentConfig};

    fn env_state() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 24.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                ..Default::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// Config: tank at 50°C (just below setpoint 52°C, within deadband → calling for heat).
    /// max_tank_temp_c is high so safety never fires.
    fn config_near_setpoint() -> EquipmentConfig {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(49.0); // 49 < 52 - 2 = 50 → calls for heat from Off
        typed.backup_enable_offset_c = Some(20.0);
        typed.min_on_time_s = Some(0.0);
        equipment_config(typed)
    }

    /// Config: tank at 40°C (well below setpoint 52°C → calling for heat even with DR offsets).
    fn config_cold_tank() -> EquipmentConfig {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(40.0);
        typed.backup_enable_offset_c = Some(20.0);
        typed.min_on_time_s = Some(0.0);
        equipment_config(typed)
    }

    fn ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            electrical: Default::default(),
            fuel: Default::default(),
            fluid: vec![hares_types::FluidAccumulator::new(
                hares_types::LoopId(1),
                hares_types::FluidType::Water,
            )],
            custom: vec![],
            humidity: vec![],
            electrical_sub_buses: Vec::new(),
        }
    }

    /// DR Moderate applies a -3°C setpoint offset. A tank at 49°C that would normally
    /// call for heat (setpoint=52°C, 49 < 50 deadband floor) must stop calling after the
    /// offset (effective setpoint=49°C; 49 is not below 49 - 2 = 47).
    #[test]
    fn hpwh_dr_moderate_reduces_setpoint() {
        let cfg = config_near_setpoint();
        let e = env_state();

        // Baseline: tank at 49°C < setpoint - deadband = 50°C → heating from Off.
        let mut eq_base = HeatPumpWH::new(cfg.clone());
        eq_base.init(&cfg, &e).unwrap();
        let mode_base = eq_base.update_control(&e);
        assert!(
            mode_base != OperatingMode::Off,
            "baseline must be heating with tank at 49°C; got {mode_base:?}"
        );

        // DR Moderate: effective setpoint = 49°C, deadband floor = 47°C → no call.
        let mut eq_dr = HeatPumpWH::new(cfg.clone());
        eq_dr.init(&cfg, &e).unwrap();
        eq_dr
            .apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::Moderate,
                duration_s: None,
            })
            .unwrap();
        assert_eq!(
            eq_dr.dr_setpoint_offset_c, -3.0,
            "Moderate DR must set offset to -3°C"
        );
        let mode_dr = eq_dr.update_control(&e);
        assert_eq!(
            mode_dr,
            OperatingMode::Off,
            "DR Moderate must suppress heating by reducing effective setpoint; got {mode_dr:?}"
        );
    }

    /// DR GridEmergency sets dr_load_fraction=0.0, which forces the HPWH fully off.
    #[test]
    fn hpwh_dr_grid_emergency_forces_off() {
        let cfg = config_cold_tank();
        let e = env_state();

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();
        assert_eq!(
            eq.dr_load_fraction, 0.0,
            "GridEmergency must set dr_load_fraction to 0"
        );

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        assert_eq!(
            eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(1.0),
            0.0,
            "compressor must be off during GridEmergency"
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::BACKUP_ELEMENT_POWER_W)
                .unwrap_or(1.0),
            0.0,
            "backup element must be off during GridEmergency"
        );
        let total_w = p.electrical.net_active_w();
        assert!(
            !eq.compressor_on,
            "compressor_on must be false during GridEmergency"
        );
        assert!(
            !eq.backup_on,
            "backup_on must be false during GridEmergency"
        );
        // Compressor and backup element must contribute zero power.
        let comp_w = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(1.0) / 1_000.0;
        let backup_w = eq
            .telemetry()
            .get(tk::BACKUP_ELEMENT_POWER_W)
            .unwrap_or(1.0)
            / 1_000.0;
        assert!(
            comp_w < 1e-9,
            "compressor power must be zero during GridEmergency, got {comp_w} kW"
        );
        assert!(
            backup_w < 1e-9,
            "backup element power must be zero during GridEmergency, got {backup_w} kW"
        );
        // When compressor is off, parasitic standby power (DEFAULT_PARASITIC_POWER_W = 1 W)
        // still draws. Total should be at most that parasitic amount.
        assert!(
            total_w <= 2.0,
            "total electrical draw must be at most parasitic standby during GridEmergency, got {total_w} W"
        );
    }

    /// The DR duration is a timestep's clock, not a control pass's: control
    /// runs after dispatch and again in `step`, so a countdown that lived
    /// there would burn multiple timesteps of the event per step. A 4-step
    /// (240 s at 60 s) GridEmergency must hold the unit off for the four steps
    /// its duration names, and the step after must heat.
    #[test]
    fn dr_duration_advances_once_per_timestep_not_per_control_pass() {
        let cfg = config_cold_tank();
        let e = env_state();
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(240.0),
        })
        .unwrap();

        for step in 0..4 {
            eq.update_control(&e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
            let draw_w = p.electrical.net_active_w();
            assert!(
                draw_w <= 2.0,
                "step {step}: the event's four named steps must all hold the \
                 unit at parasitic standby, got {draw_w} W"
            );
        }

        eq.update_control(&e);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        let comp_w = eq.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(0.0);
        let backup_w = eq
            .telemetry()
            .get(tk::BACKUP_ELEMENT_POWER_W)
            .unwrap_or(0.0);
        assert!(
            comp_w > 0.0 || backup_w > 0.0,
            "the event is over: the 40 C tank must heat, got compressor \
             {comp_w} W and backup {backup_w} W"
        );
    }

    /// DR Critical applies load_fraction=0.5. When the HPWH is in MutuallyExclusive mode
    /// and the compressor is running, backup cannot co-fire (mutual exclusion),
    /// and compressor power is scaled by the load fraction.
    #[test]
    fn hpwh_dr_critical_with_mutual_exclusion_interaction() {
        let mut typed = base_typed_config();
        // Tank at 30°C: calls for heat under both normal and DR Critical (effective sp=42, floor=40).
        typed.initial_tank_temp_c = Some(30.0);
        // Large offset: backup fires only when control_temp <= 22°C; tank at 30°C → compressor only.
        typed.backup_enable_offset_c = Some(30.0);
        typed.min_on_time_s = Some(0.0);
        // Explicit MutuallyExclusive (default, but stated for clarity).
        let cfg = equipment_config(typed);

        let e = env_state();

        // Baseline: full compressor power, no DR.
        let mut eq_base = HeatPumpWH::new(cfg.clone());
        eq_base.init(&cfg, &e).unwrap();
        let mut p_base = ports();
        eq_base
            .step(&e, Duration::from_secs(60), &mut p_base)
            .unwrap();
        let comp_w_base = eq_base
            .telemetry()
            .get(tk::COMPRESSOR_POWER_W)
            .unwrap_or(0.0);
        assert!(comp_w_base > 0.0, "baseline compressor must be running");

        // DR Critical: load_fraction=0.5 → compressor power halved.
        let mut eq_dr = HeatPumpWH::new(cfg.clone());
        eq_dr.init(&cfg, &e).unwrap();
        eq_dr
            .apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::Critical,
                duration_s: None,
            })
            .unwrap();
        assert_eq!(
            eq_dr.dr_load_fraction, 0.5,
            "Critical DR must set load fraction to 0.5"
        );

        let mut p_dr = ports();
        eq_dr.step(&e, Duration::from_secs(60), &mut p_dr).unwrap();

        let comp_w_dr = eq_dr.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(0.0);
        let backup_w_dr = eq_dr
            .telemetry()
            .get(tk::BACKUP_ELEMENT_POWER_W)
            .unwrap_or(0.0);

        // Compressor power should be ~50% of baseline.
        let ratio = comp_w_dr / comp_w_base;
        assert!(
            (ratio - 0.5).abs() < 0.05,
            "DR Critical must halve compressor power; ratio={ratio:.3}"
        );

        // Mutual exclusion must still hold: backup cannot fire while compressor runs.
        assert_eq!(
            backup_w_dr, 0.0,
            "backup element must stay off (MutuallyExclusive) even under DR Critical"
        );
        assert!(
            !eq_dr.backup_on,
            "backup_on must be false (MutuallyExclusive + compressor running)"
        );
    }

    /// Safety cutout checks max of ALL nodes, not just a single thermostat node.
    /// Any node exceeding max_tank_temp_c must trigger the cutout regardless of
    /// thermostat_upper_node configuration.
    #[test]
    fn safety_cutout_fires_when_any_node_exceeds_limit() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(20.0);
        typed.max_tank_temp_c = Some(60.0);
        typed.min_on_time_s = Some(0.0);
        let cfg = equipment_config(typed);

        let e = env_state();

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // Set node 1 above max_tank_temp_c (60°C); node 0 (thermostat) stays cold.
        eq.tank.node_temps_mut()[1] = 70.0;
        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
            OperatingMode::Off,
            "Safety must fire when ANY node exceeds max_tank_temp_c, even if thermostat node is cool"
        );
    }

    /// All nodes below max_tank_temp_c -- safety cutout must NOT fire.
    #[test]
    fn safety_cutout_does_not_fire_when_all_nodes_below_limit() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(30.0);
        typed.max_tank_temp_c = Some(55.0);
        typed.min_on_time_s = Some(0.0);
        typed.backup_enable_offset_c = Some(30.0);
        let cfg = equipment_config(typed);

        let e = env_state();

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // Hottest node below limit; tank cold so compressor should run.
        eq.tank.node_temps_mut()[0] = 54.0;

        let mode = eq.update_control(&e);
        assert_ne!(
            mode,
            OperatingMode::Off,
            "Compressor must be allowed to run when all nodes are below max_tank_temp_c"
        );
    }
}

#[cfg(test)]
mod new_feature_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, DutyCycleComponent, EnvironmentState, GridState, OperatingMode, PortSlots,
        ThermalAccumulator, ThermalCategory, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::HeatPumpWH;
    use crate::water_heater::heat_pump_wh::tests::{base_typed_config, equipment_config};
    use crate::{Equipment, EquipmentConfig, HeatPumpWaterHeaterConfig};
    use hares_types::AmbientLocation;

    fn env_at(zone_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: zone_temp_c,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                ..Default::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn base_config() -> EquipmentConfig {
        let mut typed = base_typed_config();
        typed.min_on_time_s = Some(0.0);
        equipment_config(typed)
    }

    fn ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            electrical: Default::default(),
            fuel: Default::default(),
            fluid: vec![hares_types::FluidAccumulator::new(
                hares_types::LoopId(1),
                hares_types::FluidType::Water,
            )],
            custom: vec![],
            humidity: vec![],
            electrical_sub_buses: Vec::new(),
        }
    }

    // --- Change 2: explicit lockout bounds ---

    #[test]
    fn standard_hpwh_lockout_bounds_are_ochre_values() {
        let cfg = base_config();
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(24.0)).unwrap();
        assert!(
            (eq.min_ambient_temp_c - 7.222).abs() < 1e-3,
            "standard min lockout should be 7.222, got {}",
            eq.min_ambient_temp_c
        );
        assert!(
            (eq.max_ambient_temp_c - 43.333).abs() < 1e-3,
            "standard max lockout should be 43.333, got {}",
            eq.max_ambient_temp_c
        );
    }

    #[test]
    fn explicit_lockout_bounds_are_respected() {
        let mut typed = base_typed_config();
        typed.min_ambient_temp_c = Some(2.778);
        typed.max_ambient_temp_c = Some(62.778);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(24.0)).unwrap();
        assert!(
            (eq.min_ambient_temp_c - 2.778).abs() < 1e-3,
            "configured min lockout should be 2.778, got {}",
            eq.min_ambient_temp_c
        );
        assert!(
            (eq.max_ambient_temp_c - 62.778).abs() < 1e-3,
            "configured max lockout should be 62.778, got {}",
            eq.max_ambient_temp_c
        );
    }

    #[test]
    fn explicit_lockout_config_overrides_default_bounds() {
        let mut typed = base_typed_config();
        typed.min_ambient_temp_c = Some(1.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(24.0)).unwrap();
        assert!(
            (eq.min_ambient_temp_c - 1.0).abs() < 1e-9,
            "explicit min_ambient_temp_c=1.0 must override default"
        );
    }

    #[test]
    fn unset_lost_heat_fraction_defaults_to_zero_regardless_of_zone_type() {
        let typed = HeatPumpWaterHeaterConfig {
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            cop: Some(2.5),
            backup_element_power_w: Some(4500.0),
            ua_w_per_k: None,
            setpoint_c: Some(52.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(40.0),
            tank_nodes: None,
            tempering_valve_setpoint_c: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            appliance_draw_flow_rate_source: None,
            compressor_power_w: Some(1200.0),
            backup_enable_offset_c: Some(3.0),
            min_ambient_temp_c: None,
            max_ambient_temp_c: None,
            min_on_time_s: Some(0.0),
            min_off_time_s: Some(0.0),
            hp_only_mode: Some(false),
            element_hp_control_mode: None,
            fan_power_w: Some(35.0),
            parasitic_power_w: Some(1.0),
            backup_efficiency: Some(1.0),
            shr: Some(0.88),
            lost_heat_fraction: None,
            wall_heat_fraction: None,
            capacity_biquadratic_coeffs: None,
            cop_biquadratic_coeffs: None,
            cop_curve_is_normalized: None,
            performance_adjustment: Some(1.0),
            zone_type: Some("conditioned".to_string()),
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            fixture_delivery_temp_c: None,
            low_power_hpwh: None,
            uniform_energy_factor: None,
        };
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(24.0)).unwrap();
        assert!(
            eq.lost_heat_fraction.abs() < 1e-12,
            "unset lost_heat_fraction must default to 0.0, got {}",
            eq.lost_heat_fraction
        );
    }

    // --- Change 3: wall_heat_fraction ---

    #[test]
    fn wall_heat_fraction_preserves_energy_balance_and_tracks_split() {
        let e = env_at(24.0);

        let cfg0 = base_config();
        let mut eq0 = HeatPumpWH::new(cfg0.clone());
        eq0.init(&cfg0, &e).unwrap();
        let mut p0 = ports();
        eq0.step(&e, Duration::from_secs(60), &mut p0).unwrap();
        let sens0 = p0.thermal[0].sensible_gain_w;

        let mut typed50 = base_typed_config();
        typed50.wall_heat_fraction = Some(0.5);
        let cfg50 = equipment_config(typed50);
        let mut eq50 = HeatPumpWH::new(cfg50.clone());
        eq50.init(&cfg50, &e).unwrap();
        let mut p50 = ports();
        eq50.step(&e, Duration::from_secs(60), &mut p50).unwrap();
        let sens50 = p50.thermal[0].sensible_gain_w;
        let internal50 = p50.thermal[0].sensible_for_category(ThermalCategory::InternalGain);
        let dehumid50 = p50.thermal[0].sensible_for_category(ThermalCategory::HvacDehumidification);
        let jacket50 = p50.thermal[0].sensible_for_category(ThermalCategory::JacketLoss);

        assert!(
            sens0.abs() > 1e-6,
            "baseline sensible gain must be non-zero"
        );
        let ratio = sens50 / sens0;
        assert!(
            (ratio - 1.0).abs() < 0.01,
            "total sensible gain must be preserved across the wall split: ratio={ratio:.4}"
        );
        // InternalGain must be zero: HPWH compressor zone heat is
        // HvacDehumidification, not a passive internal gain.
        assert!(
            internal50.abs() < 1e-6,
            "InternalGain must be zero when HP is running (zone heat is HvacDehumidification): {internal50:.2} W"
        );
        let skin_loss_w = eq50.telemetry().get(tk::SKIN_LOSS_W).unwrap_or(0.0);
        let wall_w = eq50
            .telemetry()
            .get(tk::WALL_SENSIBLE_GAIN_W)
            .unwrap_or(0.0);
        assert!(
            (dehumid50 - wall_w).abs() < 1.0,
            "HvacDehumidification must equal wall share of HP waste heat (zone-half at wf=0.5): {dehumid50:.2} vs {wall_w:.2}"
        );
        assert!(
            (jacket50 - wall_w - skin_loss_w).abs() < 1.0,
            "jacket loss must equal wall share plus skin loss: {jacket50:.2} vs wall={wall_w:.2} + skin={skin_loss_w:.2}"
        );
        assert!(
            (wall_w.abs() - (sens0 - skin_loss_w).abs() * 0.5).abs() < 1.0,
            "wall_sensible_gain_w telemetry must be half of HP waste heat: {wall_w:.2} vs {:.2}",
            (sens0 - skin_loss_w).abs() * 0.5
        );
    }

    // --- Change 4: hp_only_mode ---

    #[test]
    fn hp_only_mode_disables_backup_element() {
        let mut typed = base_typed_config();
        typed.hp_only_mode = Some(true);
        typed.initial_tank_temp_c = Some(20.0);
        typed.backup_enable_offset_c = Some(5.0);
        typed.element_hp_control_mode = Some("Simultaneous".into());
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(24.0)).unwrap();
        for _ in 0..5 {
            let mut p = ports();
            eq.step(&env_at(24.0), Duration::from_secs(60), &mut p)
                .unwrap();
            assert!(
                !eq.backup_on,
                "backup element must remain off in hp_only_mode"
            );
        }
    }

    #[test]
    fn without_hp_only_mode_backup_fires_when_tank_cold() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(20.0);
        typed.backup_enable_offset_c = Some(5.0);
        typed.element_hp_control_mode = Some("Simultaneous".into());
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(24.0)).unwrap();
        let mode = eq.update_control(&env_at(24.0));
        assert_eq!(
            mode,
            OperatingMode::HeatingHPAndER,
            "Simultaneous + cold tank + no hp_only_mode must produce HeatingHPAndER"
        );
    }

    // --- Change 5: min_off_time_s ---

    #[test]
    fn min_off_time_prevents_early_compressor_restart() {
        let mut typed = base_typed_config();
        typed.min_off_time_s = Some(120.0);
        let cfg = equipment_config(typed);
        let e = env_at(24.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert!(eq.compressor_on, "compressor should be running initially");

        eq.setpoint_c = eq.telemetry().get(tk::TANK_AVG_TEMP_C).unwrap_or(40.0) - 20.0;
        let mut p2 = ports();
        eq.step(&e, Duration::from_secs(60), &mut p2).unwrap();
        assert!(!eq.compressor_on, "compressor should now be off");
        assert!(
            eq.compressor_off_since_s.is_some(),
            "compressor_off_since_s must start counting after shutdown"
        );

        // 50 C keeps the roughly 40 C tank above the 37 C backup threshold,
        // so the restart decision belongs to the compressor, not the element.
        eq.setpoint_c = 50.0;
        let mode = eq.update_control(&e);
        assert!(
            !eq.compressor_on,
            "compressor must not restart before min_off_time_s (off_since<120s), mode={mode:?}"
        );

        if let Some(t) = eq.compressor_off_since_s.as_mut() {
            *t = 121.0;
        }
        let mode_after = eq.update_control(&e);
        assert!(
            eq.compressor_on,
            "compressor must restart once min_off_time_s elapsed, mode={mode_after:?}"
        );
    }

    #[test]
    fn compressor_off_timer_resets_when_compressor_starts() {
        let cfg = base_config();
        let e = env_at(24.0);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        eq.compressor_off_since_s = Some(200.0);
        eq.compressor_on = false;

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        assert!(
            eq.compressor_on,
            "compressor must be on after step with call for heat"
        );
        assert!(
            eq.compressor_off_since_s.is_none(),
            "compressor_off_since_s must be None while compressor is running"
        );
    }

    // ── Split duty cycle tests ─────────────────────────────────────

    #[test]
    fn split_duty_cycle_curtails_compressor_independently() {
        let mut typed = base_typed_config();
        typed.setpoint_c = Some(50.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(20.0)).expect("init");

        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: None,
            component: Some(DutyCycleComponent::Compressor),
        })
        .expect("compressor duty cycle accepted");

        assert!(
            (eq.hp_duty_cycle - 0.5).abs() < 1e-10,
            "hp_duty_cycle should be 0.5, got {}",
            eq.hp_duty_cycle
        );
        assert!(
            (eq.er_duty_cycle - 1.0).abs() < 1e-10,
            "er_duty_cycle should remain 1.0, got {}",
            eq.er_duty_cycle
        );
    }

    #[test]
    fn split_duty_cycle_curtails_backup_independently() {
        let mut typed = base_typed_config();
        typed.setpoint_c = Some(50.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(20.0)).expect("init");

        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: Some(DutyCycleComponent::BackupElement),
        })
        .expect("backup duty cycle accepted");

        assert!(
            (eq.er_duty_cycle - 0.0).abs() < 1e-10,
            "er_duty_cycle should be 0.0, got {}",
            eq.er_duty_cycle
        );
        assert!(
            (eq.hp_duty_cycle - 1.0).abs() < 1e-10,
            "hp_duty_cycle should remain 1.0, got {}",
            eq.hp_duty_cycle
        );
    }

    #[test]
    fn whole_equipment_duty_cycle_applies_to_both_components() {
        let mut typed = base_typed_config();
        typed.setpoint_c = Some(50.0);
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(20.0)).expect("init");

        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.3,
            period_s: None,
            component: None,
        })
        .expect("whole-equipment duty cycle accepted");

        assert!(
            (eq.duty_cycle - 0.3).abs() < 1e-10,
            "duty_cycle should be 0.3, got {}",
            eq.duty_cycle
        );
        assert!(
            (eq.hp_duty_cycle - 1.0).abs() < 1e-10,
            "hp_duty_cycle should remain 1.0"
        );
        assert!(
            (eq.er_duty_cycle - 1.0).abs() < 1e-10,
            "er_duty_cycle should remain 1.0"
        );
    }

    #[test]
    fn compressor_kw_and_element_kw_present_and_sum_to_electric_kw_without_fan() {
        let mut typed = base_typed_config();
        typed.initial_tank_temp_c = Some(40.0);
        typed.fan_power_w = Some(0.0);
        typed.parasitic_power_w = Some(0.0);
        let cfg = equipment_config(typed);

        let mut eq = HeatPumpWH::new(cfg.clone());
        eq.init(&cfg, &env_at(20.0)).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatPumpWH,
        })
        .unwrap();

        let mut p = ports();
        eq.step(&env_at(20.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let electric_w = eq
            .telemetry()
            .get(tk::ELECTRIC_KW)
            .expect("ELECTRIC_KW must be present");
        let compressor_w = eq
            .telemetry()
            .get(tk::COMPRESSOR_KW)
            .expect("COMPRESSOR_KW must be present");
        let element_w = eq
            .telemetry()
            .get(tk::ELEMENT_KW)
            .expect("ELEMENT_KW must be present");

        assert!(
            electric_w > 0.0,
            "HPWH must be drawing power for this test to be meaningful"
        );
        let sub_sum = compressor_w + element_w;
        let rel_err = (sub_sum - electric_w).abs() / electric_w.max(f64::MIN_POSITIVE);
        assert!(
            rel_err < 1e-9,
            "compressor_w {compressor_w:.6} + element_w {element_w:.6} = {sub_sum:.6} \
             must equal electric_w {electric_w:.6} (rel_err={rel_err:.2e})"
        );
    }

    /// A heat pump water heater in an HPXML location with no modeled zone
    /// runs against the "other multifamily buffer space" air instead of a
    /// zone. The environment carries distinct air states per placement, so
    /// the read proves which source the equipment uses, and the evaporator
    /// inlet takes that placement's own wet-bulb, not its dry-bulb.
    #[test]
    fn heat_pump_wh_ambient_source_for_other_multifamily_buffer_space_location() {
        let mut typed = base_typed_config();
        typed.zone_id = None;
        typed.zone_type = Some("other multifamily buffer space".to_string());
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        let mut e = env_at(22.0);
        e.weather.outdoor_temp_c = 2.0;
        e.ambient_other_space_c = super::super::siting::test_ambient_air();
        eq.init(&cfg, &e).unwrap();
        assert_eq!(
            eq.ambient_location(),
            Some(AmbientLocation::OtherMultifamilyBufferSpace),
            "init must resolve the classified ambient placement"
        );
        assert_eq!(eq.descriptor().zone, None);
        let inlet = eq.resolve_inlet(&e).unwrap();
        assert!((inlet.dry_bulb_c - 12.0).abs() < 1e-9);
        assert!((inlet.wet_bulb_c - 8.0).abs() < 1e-9);
    }

    #[test]
    fn heat_pump_wh_errors_on_unresolved_zone_and_unclassified_location() {
        let mut typed = base_typed_config();
        typed.zone_id = None;
        typed.zone_type = Some("in between somewhere".to_string());
        let cfg = equipment_config(typed);
        let mut eq = HeatPumpWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env_at(21.0))
            .expect_err("an unclassifiable location with no zone must fail init");
        let message = err.to_string();
        assert!(
            message.contains("HPWH"),
            "the error must name the water heater, got: {message}"
        );
        assert!(
            message.contains("in between somewhere"),
            "the error must name the unresolved zone_type, got: {message}"
        );
    }
}
