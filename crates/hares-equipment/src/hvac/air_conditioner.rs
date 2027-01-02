//! Central and room air conditioner models.

use std::borrow::Cow;
use std::time::Duration;

// The cooling core's SHR telemetry-key allocation accumulator, read by
// the site's witness test only: the step's SHR write goes through
// `Telemetry::set_cached`, whose `set_or_register` fallback registers the
// key once (the owned key's `String` is the registration's, paid once per
// run) and whose cached slot updates it in place after, so every cooling
// step after the first allocates nothing. The counting allocator is
// installed by this crate's test build alone.
#[cfg(test)]
thread_local! {
    static COOLING_SHR_TELEMETRY_SITE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The accumulator's read-and-reset, for the witness test. Thread-local:
/// the coverage build runs the suite in one process on many threads, so a
/// process-global accumulator would count other threads' SHR writes inside
/// this thread's witness window.
#[cfg(test)]
pub(crate) fn cooling_shr_telemetry_site() -> u64 {
    COOLING_SHR_TELEMETRY_SITE.take()
}

#[cfg(test)]
thread_local! {
    static IDEAL_STAGE_EVALUATION_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Read-and-reset the ideal stage-ladder evaluation count for the current
/// test thread, proving previews and commit share one psychrometric ladder.
#[cfg(test)]
pub(crate) fn take_ideal_stage_evaluations() -> u64 {
    IDEAL_STAGE_EVALUATION_COUNT.take()
}

use chrono::{DateTime, FixedOffset};
use hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;
use hares_physics::ground::SourceTemperature;
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentHealthCounts, EquipmentId, ExecutionStage, FuelType, HaresError,
    HvacControllerSnapshot, HvacControllerUpdate, OperatingMode, PortContribution, PortDeclaration,
    PortSlots, ResolvedHvacController, Telemetry, TelemetryField, TelemetrySlotCache,
    ThermalCategory, Warning, demand_response_command,
};
use serde::{Deserialize, Serialize};

use hares_types::telemetry_keys as tk;

#[cfg(test)]
use crate::HvacSetpointConfig;
use crate::{
    Equipment, EquipmentConfig, EquipmentRegistry, ThermostatSetpointState, load_versioned,
    try_save_versioned,
};

use super::ac_config::{
    CentralAirConditionerConfig, DEFAULT_MIN_OAT_COMPRESSOR_COOLING_C, RoomAcConfig,
    default_cooling_curve_pair, default_telemetry, telemetry_fields,
};
use super::coil_physics::{CoilResult, calculate_shr};
use super::crankcase::{
    DEFAULT_CRANKCASE_HEATER_THRESHOLD_C, DEFAULT_CRANKCASE_HEATER_W, crankcase_power_w,
};
mod dynamic_cooling;
use dynamic_cooling::{
    DynamicReachabilityInputs, StaticDuctFallback, evaluate_dynamic_ideal_cooling,
    find_dynamic_net_cooling_solution,
};

use super::default_curves::BiquadraticCurveSource;
use super::duct_distribution::{
    DuctDistributionSnapshot, DuctDistributionState, DynamicDuctDelivery, directional_duct_loss_w,
};
use super::heat_pump::mini_split_fallback_capacity_ratios;
use super::hvac_core::{BiquadraticStageEvaluation, MAX_SPEEDS};
use super::ideal_cooling::{
    IdealCoolingInputs, IdealCoolingMode, IdealCoolingOutcome, IdealCoolingSolution,
    IdealCoolingStage, solve_ideal_cooling,
};
use super::latent_degradation::compute_coil_ao_by_stage;
use super::speed_control::{SpeedSelection, interpolate_speed_stages};
use super::staging::{
    DEFAULT_PLF_DEGRADATION_COEFF, DEFAULT_STARTUP_CD, blend_discrete_stage_capacity_weighted,
    blend_discrete_stage_rate,
};
use super::{
    HvacEquipment, HvacEquipmentType, RuntimeSetpointOverride, SpeedControlMode, ThermostatMode,
    helpers::{
        HvacHelperTelemetryCaches, lookup_zone, outage_forces_off, publish_high_side_curve_clamp,
        register_ebm_telemetry_keys, resolve_served_zone, resolve_setpoints_for_control_shortcut,
        served_zone_ports, step_equivalent_battery, unavailable_period_forces_off,
        write_ebm_telemetry,
    },
    thermostat::DrSetpoint,
};
use crate::config::{constructor_equipment_id, constructor_zone_id};

pub struct AirConditioner {
    pub(super) core: CoolingCore,
}

pub struct RoomAC {
    core: CoolingCore,
}

pub(super) struct CoolingCore {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    pub(super) hvac: HvacEquipment,
    operating_mode: OperatingMode,
    /// How the equipment determines its source-side temperature for curve evaluation.
    pub(super) source_temp: SourceTemperature,
    run_time_s: f64,
    cycle_on_steps: u64,
    cycle_off_steps: u64,
    crankcase_heater_on: bool,
    crankcase_heater_w: f64,
    /// Rated crankcase heater power [W]; loaded from config, variant-dependent default.
    pub(super) crankcase_rated_w: f64,
    /// Outdoor temperature threshold [°C] below which crankcase heater activates.
    pub(super) crankcase_threshold_c: f64,
    /// Optional polynomial coefficients [c0, c1, c2] for temperature-dependent
    /// crankcase heater capacity: effective_w = rated_w * (c0 + c1*T + c2*T^2).
    crankcase_capacity_curve: Option<[f64; 3]>,
    /// Runtime fraction of the cooling coil in the most recent step (PLR value).
    /// Scales the crankcase heater's draw by the coil's off fraction and answers
    /// the cooler's compressor-ran read for its own step bookkeeping.
    pub(super) last_cooling_rtf: f64,
    /// Compressor power of the most recent step [W], after the bus-voltage
    /// response and bus energized-fraction scaling. Used by the GSHP cooler
    /// for the borehole heat-rejection balance, which pairs it with the
    /// served coil sensible and latent values.
    pub(super) last_compressor_w: f64,
    /// The moment's nominal component draw of the most recent step (W, the
    /// components' pre-scaling sum at the reference voltage): the premise
    /// aggregate's weight for this unit, which un-scales the stepped draw
    /// through the assembled response it reports. `None` when the step drew
    /// nothing.
    pub(super) last_nominal_draw_w: Option<f64>,
    flow_fraction_correction: f64,
    coil_ao_by_stage: Vec<f64>,
    is_room_ac: bool,
    /// Rated SHR at AHRI conditions: the per-stage coil Ao seed when the
    /// config declares no per-stage SHRs, and the baseline of the
    /// `rated_latent_w` observe diagnostic.
    rated_shr: f64,
    /// Per-stage rated SHR values, if provided by config.
    pub(crate) stage_shrs: Vec<f64>,
    last_adp_c: f64,
    last_bypass_factor: f64,

    /// Minimum outdoor air temperature for compressor operation [°C].
    /// EnergyPlus `DXCoils.cc:731`: `minOATCompDXCooling = -25.0`.
    pub(super) min_oat_cooling_c: f64,
    /// Transient flag: true when the current step's cooling was suppressed
    /// by the OAT lockout; consumed by step() for telemetry.
    cooling_oat_locked_out: bool,

    // --- Outdoor-air economizer (the OA damper's composition surface) ---
    /// The resolved economizer declaration, `None` when unconfigured: no
    /// damper, no economizer telemetry.
    economizer: Option<ResolvedEconomizer>,
    /// The step's damper position as the fraction of the design flow,
    /// decided per step in update_control (the changeover's rule and the
    /// damper's lockouts); 0.0 when the unit has no economizer. Per-step
    /// control state, recomputed from the step's own outdoor and mode
    /// state: not checkpoint state.
    damper_position_fraction: f64,
    /// The step's damper OA flow [m³/s] the fan passes (zero when the fan
    /// is off): the value the fan's energy accounts and the telemetry
    /// publishes.
    economizer_oa_flow_m3_s: f64,
    /// The step's free-cooling credit [W]: the outdoor air's sensible
    /// cooling the damper delivered, credited against the DX stage load.
    economizer_free_cooling_w: f64,
    // --- Ideal capacity (solver-driven) ---
    /// Cached from the last control pass; every real cooling equipment class
    /// routes to ideal capacity at every timestep.
    use_ideal: bool,
    /// Solver-provided ideal capacity [W]; set via IdealCapacity signal.
    ideal_capacity_w: f64,
    /// Whether an IdealCapacity signal arrived this step. The capacity's
    /// own field clears at each step's end (a stale capacity must never
    /// deliver), so a zero reading cannot distinguish "the solve said
    /// nothing needed" from "the pipeline starved the solve"; this flag
    /// carries the distinction, and a starved step counts in the
    /// equipment's health (`ideal_capacity_unsolved_steps`). Per-step
    /// bookkeeping, not checkpoint state: it clears at every step's end,
    /// so a restore always finds it false.
    ideal_capacity_signal_arrived: bool,
    /// The run-total starvation count, drained into the run's health at
    /// every step (`take_health_counts`): always zero at a step boundary,
    /// so it needs no checkpoint section. The run's own total rides the
    /// checkpoint's health section.
    ideal_capacity_unsolved_steps: u64,
    /// Transient preview of the thermostat mode the committing pass would
    /// land on this step, resolved by `prepare_control` for the solver's
    /// pre-dispatch `ideal_target()`. Never checkpointed: cleared on init,
    /// restore, reset, and at the entry of both control passes.
    preview_thermostat_mode: Option<ThermostatMode>,
    /// The step's thermostat cooling call, set by `prepare_control` from the
    /// preview and refreshed by `update_control` from the committed mode. The
    /// delivery predicate reads it so a mid-band solve whose thermostat
    /// commits `Off` reports no delivery, without resurrecting the previous
    /// step's mode. Never checkpointed: cleared on init, restore, reset, and
    /// at the entry of both control passes.
    step_cooling_call: bool,

    // --- External control signals (sticky) ---
    ctrl_duty_cycle: f64,
    ctrl_power_limit_w: f64,
    ctrl_mode_override: Option<OperatingMode>,

    // --- Transient signals (reset each step) ---
    ctrl_load_fraction: f64,

    // --- Demand response state ---
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duty_cycle: f64,
    dr_duration_remaining_s: Option<f64>,
    dr_level: DRLevel,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// applies to the compressor component (class default pf 0.96, or a
    /// user `"zip"` override), whose real polynomial scales the
    /// compressor's draw at the bus voltage through the recorded deep-sag
    /// form (as fitted: the recorded Hajagos & Danai row); Q comes from
    /// `ZipLoad::reactive_var` per component (see `hvac::reactive`).
    zip: hares_physics::zip::ResolvedZip,
    /// The indoor blower / condenser fan motor component's REACTIVE row
    /// (pf 0.87), derived at init via `hvac::reactive::secondary_motor_zip`:
    /// the reactive sum's surface, the unit-level pf = 0.0 sentinel
    /// included. The blower's REAL response never consults this row; it
    /// evaluates the physical `hvac::reactive::FAN_MOTOR_ZIP` row.
    fan_zip: hares_physics::zip::ZipLoad,
    /// Memos of `zip.pf` and `fan_zip.pf`'s tangents, refreshed when the
    /// owning rows are (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    fan_zip_pf_cache: hares_physics::zip::PowerFactorCache,
    telemetry_caches: AcTelemetryCaches,
    /// Single-entry condition-keyed cache of the full-on ideal cooling stage
    /// ladder and zone wet-bulb temperature, shared across Step 1c/2a/interlock
    /// previews and committing capacity resolution. Keyed on exact bit patterns
    /// of every psychrometric and curve input; zero heap allocations.
    ideal_stage_cache: std::sync::Mutex<Option<CachedIdealStageEvaluation>>,
}

/// Slot caches for the cooling core's hot-loop telemetry writes (including
/// the GSHP/WSHP cooler's delegated pump and total writes) and the shared
/// HVAC helper channels, so a steady-state step resolves each dense slot
/// without hashing its key. A schema change (re-init or restore) refreshes a
/// cache in place.
#[derive(Debug, Default)]
struct AcTelemetryCaches {
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    pump_power_kw: TelemetrySlotCache,
    sensible_cooling_w: TelemetrySlotCache,
    latent_cooling_w: TelemetrySlotCache,
    coil_sensible_cooling_w: TelemetrySlotCache,
    coil_latent_cooling_w: TelemetrySlotCache,
    shr: TelemetrySlotCache,
    latent_gains_w: TelemetrySlotCache,
    fan_heat_w: TelemetrySlotCache,
    main_power_kw: TelemetrySlotCache,
    duct_loss_w: TelemetrySlotCache,
    duct_infiltration_w: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
    cooling_oat_lockout: TelemetrySlotCache,
    economizer_oa_damper_position: TelemetrySlotCache,
    economizer_oa_flow_m3_s: TelemetrySlotCache,
    economizer_free_cooling_w: TelemetrySlotCache,
    speed_index: TelemetrySlotCache,
    cop: TelemetrySlotCache,
    runtime_fraction: TelemetrySlotCache,
    compressor_kw: TelemetrySlotCache,
    fan_kw: TelemetrySlotCache,
    crankcase_kw: TelemetrySlotCache,
    supply_temp_c: TelemetrySlotCache,
    apparatus_dew_point_c: TelemetrySlotCache,
    bypass_factor: TelemetrySlotCache,
    max_capacity_fraction: TelemetrySlotCache,
    heating_setpoint_c: TelemetrySlotCache,
    cooling_setpoint_c: TelemetrySlotCache,
    schedule_heating_setpoint_c: TelemetrySlotCache,
    schedule_cooling_setpoint_c: TelemetrySlotCache,
    runtime_heating_setpoint_c: TelemetrySlotCache,
    runtime_cooling_setpoint_c: TelemetrySlotCache,
    speed_frac: TelemetrySlotCache,
    part_load_ratio: TelemetrySlotCache,
    part_load_factor: TelemetrySlotCache,
    startup_multiplier: TelemetrySlotCache,
    time_since_start_min: TelemetrySlotCache,
    duty_cycle: TelemetrySlotCache,
    time_at_current_speed_s: TelemetrySlotCache,
    mode_duration_s: TelemetrySlotCache,
    min_on_time_s: TelemetrySlotCache,
    min_off_time_s: TelemetrySlotCache,
    #[cfg(feature = "observe")]
    startup_timer_reset_count: TelemetrySlotCache,
    helpers: HvacHelperTelemetryCaches,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AirConditionerState {
    mode: ThermostatMode,
    duty_cycle: f64,
    last_mode_switch_at: Option<DateTime<FixedOffset>>,
    mode_start_at: Option<DateTime<FixedOffset>>,
    runtime_setpoints: Option<RuntimeSetpointOverride>,
    operating_mode: OperatingMode,
    run_time_s: f64,
    cycle_on_steps: u64,
    cycle_off_steps: u64,
    crankcase_heater_on: bool,
    startup_c_d: f64,
    startup_time_since_start_min: f64,
    startup_was_on: bool,
    startup_reset_count: u64,
    plf_state: f64,
    last_speed_index: usize,
    last_speed_frac: f64,
    electric_w: f64,
    /// The moment's assembled base (the components' pre-scaling draw), the
    /// pair to `electric_w`: the premise aggregate un-scales the
    /// checkpointed draw through it, so the two faces travel together.
    last_nominal_draw_w: Option<f64>,
    sensible_cooling_w: f64,
    latent_cooling_w: f64,
    /// The last cooling step's SHR, `None` while the unit has never cooled:
    /// the telemetry map's null-until-first-cooling timeline (the step
    /// registers the key at the first cooling step) survives the round
    /// trip, so a restored never-cooled unit's map matches a
    /// continuously-run one's.
    shr: Option<f64>,
    // --- Sticky control signals ---
    ctrl_duty_cycle: f64,
    /// None means unlimited; f64::INFINITY does not serialize cleanly with postcard.
    ctrl_power_limit_w: Option<f64>,
    ctrl_mode_override: Option<OperatingMode>,
    // --- Demand response state ---
    dr_level: DRLevel,
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duty_cycle: f64,
    dr_duration_remaining_s: Option<f64>,
    last_adp_c: f64,
    last_bypass_factor: f64,
    thermostat_hysteresis_c: f64,
    controller: HvacControllerSnapshot,
    time_at_current_speed_s: f64,
    // --- Thermostat short-cycle protection (survives warmup restart) ---
    min_on_time_s: f64,
    min_off_time_s: f64,
    duct: Option<DuctDistributionSnapshot>,
}

// Version 2: dropped the redundant `operating_mode_code` field (telemetry mode
// code is now always recomputed from `operating_mode` via `OperatingMode::as_code`).
// Version 3: added `min_on_time_s`/`min_off_time_s` for short-cycle protection persistence.
// Version 4: added `startup_was_on` for edge-detection persistence across checkpoint restart.
// Version 5: `shr` became `Option<f64>`: `None` until the unit's first
// cooling step, so the restore writes the telemetry key only when a cooled
// step produced a value and a restored never-cooled unit's map matches a
// continuously-run one's instead of gaining a 1.0 sentinel key. Also added
// `last_nominal_draw_w`, the assembled base that un-scales the checkpointed
// moment draw for the premise aggregate.
// Version 6: `sensible_cooling_w`/`latent_cooling_w` persist the served
// post-DSE values instead of the gross 1.0x values, so a v5 blob is refused
// rather than silently reinterpreting its magnitudes.
// Version 7: the declared load fraction no longer scales the served surfaces
// (the sequential allocator sets the served share), so a v6 blob's magnitudes
// are not the values this build writes and are refused rather than silently
// reinterpreted.
// Version 8: added the controller snapshot (metadata plus configured
// hysteresis) beside the runtime event band; restore validates it with the
// band and the demand-response timer before mutating any state.
// Version 9: added the postcard-safe duct-distribution snapshot beside the
// runtime state; a v8 blob is refused.
// Version 10: added `startup_reset_count` so a restored unit's startup timer
// counter matches the continuous run; a v9 blob is refused.
const AC_CHECKPOINT_VERSION: u32 = 10;

/// The economizer's resolved declaration: the config's damper and changeover
/// with the damper's minimum flow clamped to its limit (the clamp counted at
/// init). `None` configures no damper: the unit has no economizer state, its
/// telemetry carries no economizer keys, and its frames match a
/// damper-free unit bitwise.
#[derive(Clone, Debug)]
pub(super) struct ResolvedEconomizer {
    /// The changeover setpoint [°C]: the outdoor dry-bulb below which the
    /// damper opens for free cooling (ASHRAE 90.1-2022 §6.5.1.4 guidance).
    pub(super) changeover_setpoint_c: f64,
    /// The damper's declaration with the minimum's clamp applied: the
    /// lockouts, the design flow and the clamped minimum flow (the IAQ
    /// floor the step's OA flow never passes below while the fan runs).
    pub(super) damper: crate::hvac::oa_damper::OaDamperConfig,
    /// The minimum position as the fraction of the design flow: the
    /// published damper-position telemetry's value at the minimum.
    pub(super) minimum_position_fraction: f64,
}

/// The dynamic-duct commit inputs carried from the coil resolution into the
/// service boundary, where bus availability and control multipliers scale the
/// final airstream before the coupled duct forward model runs.
#[derive(Clone, Copy, Debug)]
enum DynamicCoolingCommit {
    /// The ideal solve found no feasible net-cooling point; the step holds
    /// the coil and fan off with the same off-step bookkeeping as a forward
    /// duct hold-off.
    HeldOff,
    Dynamic {
        /// Selected stage airflow [m^3/s].
        flow_m3_s: f64,
        /// Full-on coil-plus-economizer sensible cooling at the selected
        /// stage before control, voltage, and availability scaling [W].
        on_cycle_coil_econ_cooling_w: f64,
        /// Full-on blower plus outdoor-air fan shaft heat [W].
        full_on_fan_heat_w: f64,
    },
    StaticFallback {
        served_fraction: f64,
        duct_loss_fraction: f64,
    },
}

#[derive(Clone, Copy)]
struct PerformanceResult {
    sensible_cooling_w: f64,
    latent_cooling_w: f64,
    compressor_w: f64,
    fan_w: f64,
    shr: f64,
    /// Supply air dry-bulb temperature [°C] from the coil solver.
    supply_temp_c: f64,
    /// Runtime fraction (PLR / PLF) for this step -- used for crankcase accounting.
    rtf: f64,
    /// The economizer's free-cooling credit actually applied to the DX
    /// stage load this step [W] (zero when no economizer or the damper
    /// never left the minimum position).
    economizer_credit_w: f64,
    /// Base runtime fraction (PLR / PLF) used by the dynamic duct forward
    /// conduction and infiltration composition.
    duct_runtime_fraction: f64,
    /// Dynamic-duct commit data; `None` on static, unity, Room AC, and
    /// ductless paths.
    dynamic_duct: Option<DynamicCoolingCommit>,
    /// The arrived ideal request has no feasible net-cooling operating point,
    /// so the service boundary must roll the attempted step back to off-step
    /// bookkeeping on both static and dynamic duct paths.
    held_off: bool,
}

/// The coil's resolved operating point at the current conditions: the
/// selected stage bracket, the entering-air psychrometrics, and the
/// curve-corrected steady capacity. The committing `calculate_performance`
/// and the non-ideal delivery predicate share this resolution, so a curve
/// that clamps the selected cooling bracket to zero suppresses both together
/// instead of only the step.
struct CoilCapacityPoint {
    speed_index: usize,
    eval_speed_frac: f64,
    clamp_speed_frac: f64,
    num_speeds: usize,
    stage_eir: f64,
    flow_m3_s_for_fan: f64,
    coil_entering_db_c: f64,
    cap_eval: BiquadraticStageEvaluation,
    eir_ratio_base: f64,
    /// The step's delivered part-load ratio.
    plr: f64,
    /// The duty cycle `calculate_performance` writes back to the runtime.
    duty_cycle: f64,
    /// An ideal multi-stage reselection's `(speed_index, speed_frac)` to
    /// write back, or `None` when the bracket was not reselected.
    reselected_speed: Option<(usize, f64)>,
    /// The selected bracket's curve-corrected steady capacity.
    steady_capacity_w: f64,
    /// Whether the ideal variable-speed path reselected its bracket this step.
    is_ideal_variable_speed: bool,
    /// Whether a discrete multi-stage ideal path reselected its bracket.
    is_ideal_discrete: bool,
    /// The curve-corrected capacity ladder's maximum at the current
    /// conditions (the ideal paths' delivery ceiling); zero for every other
    /// mode.
    ideal_max_capacity_w: f64,
    /// The ideal inversion's selected pre-startup total capacity for the
    /// variable-speed ideal path (clamped to the capacity ceiling). `None`
    /// when the variable-speed ideal path has no positive-net solution.
    selected_ideal_total_before_startup_w: Option<f64>,
    /// Full-on blended blower power for the selected variable-speed ideal
    /// operating point [W], overriding the cubic-of-blended-flow fan read so
    /// the inversion's linear stage fan blend reaches the metered fan draw.
    ideal_blower_fan_power_w: Option<f64>,
    /// The selected bracket's stage coil evaluations from the ideal solver,
    /// reused by `calculate_performance` so the step solves each stage coil
    /// once.
    precomputed_coils: Option<(CoilResult, Option<CoilResult>)>,
    /// The extensive blend for a full-on discrete multi-stage ideal bracket:
    /// mid-bracket or at or above the top stage. `None` for every other path.
    discrete_stage_blend: Option<DiscreteStageBlend>,
    /// Damper position used by the ideal inversion and dynamic delivery
    /// predicate. Commit resolves the same position for the current step.
    damper_position_fraction: f64,
    /// Corrected static duct fallback selected by the dynamic-duct ideal
    /// evaluation when the mechanical-flow direction is unknown.
    ideal_duct_fallback: Option<StaticDuctFallback>,
    high_side_clamped: bool,
}

/// What an ideal cooling evaluation is asked to resolve: the maximum
/// reachable net-sensible delivery when previewing a call, or a specific
/// positive pre-DSE net-sensible cooling demand.
#[derive(Clone, Copy, Debug)]
enum IdealCoolingPreview {
    Reachability,
    Request { pre_dse_w: f64 },
}

/// Shared step conditions for one ideal cooling evaluation.
#[derive(Clone, Copy)]
struct IdealCoolingConditions<'a> {
    env: &'a EnvironmentState,
    zone_id: hares_types::ZoneId,
    zone: &'a hares_types::ZoneState,
    num_speeds: usize,
    source_temp_c: f64,
    damper_position_fraction: f64,
}

/// Stack-bounded stage evaluation for the ideal cooling inversion: one
/// full-on stage coil evaluation per populated ladder stage, plus the
/// curve-corrected capacities and cubic blower powers the solver consumes.
#[derive(Clone, Copy)]
struct IdealStageEvaluation {
    stages: [IdealCoolingStage; MAX_SPEEDS],
    flow_m3_s: [f64; MAX_SPEEDS],
    coils: [Option<CoilResult>; MAX_SPEEDS],
    count: usize,
    max_capacity_w: f64,
}

/// Bitwise condition key for [`CachedIdealStageEvaluation`]. Every input to
/// `zone_wet_bulb_c` and `evaluate_ideal_cooling_stages` is compared by exact
/// IEEE-754 bit pattern so changed conditions or retries never reuse a stale
/// stage ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IdealStageCacheKey {
    zone_temp_bits: u64,
    zone_humidity_bits: u64,
    pressure_kpa_bits: u64,
    source_temp_bits: u64,
    num_speeds: usize,
    flow_fraction_correction_bits: u64,
}

#[derive(Clone, Copy)]
struct CachedIdealStageEvaluation {
    key: IdealStageCacheKey,
    zone_wb_c: f64,
    eval: IdealStageEvaluation,
}

/// Extensive blend of a full-on discrete multi-stage ideal bracket.
///
/// The adjacent stages blend by their corrected capacities rather than by
/// their nominal capacities: the delivered capacity and compressor power are
/// the extensive stage sums, and the diagnostic coil quantities stay the
/// linear stage blend. The blend carries no allocation.
struct DiscreteStageBlend {
    /// Corrected full-on capacity of the bracket's low stage [W].
    low_corrected_capacity_w: f64,
    /// Corrected full-on capacity of the bracket's high stage [W].
    high_corrected_capacity_w: f64,
    /// Capacity-weighted corrected full-on EIR over the bracket.
    effective_eir: f64,
    /// Blended full-on indoor fan power [W].
    fan_power_w: f64,
}

impl AirConditioner {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        Self {
            core: CoolingCore::new(config, false),
        }
    }

    /// Calculate crankcase heater power.
    ///
    /// Draws power only when the cooling coil is not running and the
    /// outdoor temperature is below the threshold.
    #[cfg(test)]
    pub(super) fn crankcase_heater_power(&self, outdoor_temp_c: f64, cooling_rtf: f64) -> f64 {
        self.core
            .crankcase_heater_power_internal(outdoor_temp_c, cooling_rtf)
    }

    /// Publish the GSHP/WSHP ground-loop pump draw on the inner cooling core
    /// after its step has completed, through the shared slot cache.
    pub(super) fn publish_pump_power_kw(&mut self, value: f64) {
        self.core.telemetry.set_existing_cached(
            &mut self.core.telemetry_caches.pump_power_kw,
            tk::PUMP_POWER_KW,
            value,
        );
    }

    /// Publish the unit's total active draw (the inner step's compressor, fan
    /// and crankcase plus the cooler's pump) after the inner step.
    pub(super) fn publish_total_electric_kw(&mut self, value: f64) {
        self.core.telemetry.set_existing_cached(
            &mut self.core.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            value,
        );
    }

    /// Publish the unit's total reactive draw after the inner step.
    pub(super) fn publish_total_reactive_kvar(&mut self, value: f64) {
        self.core.telemetry.set_existing_cached(
            &mut self.core.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            value,
        );
    }

    /// The served coil sensible/latent cooling the most recent inner step
    /// published, read through the shared slot caches (the GSHP cooler's
    /// borehole heat-rejection balance).
    pub(super) fn coil_cooling_w(&mut self) -> (f64, f64) {
        let sensible = self
            .core
            .telemetry_caches
            .coil_sensible_cooling_w
            .get(&self.core.telemetry, tk::COIL_SENSIBLE_COOLING_W)
            .unwrap_or(0.0);
        let latent = self
            .core
            .telemetry_caches
            .coil_latent_cooling_w
            .get(&self.core.telemetry, tk::COIL_LATENT_COOLING_W)
            .unwrap_or(0.0);
        (sensible, latent)
    }

    /// The inner cooler's post-`PowerLimit` compressor runtime fraction.
    pub(super) fn last_cooling_rtf(&self) -> f64 {
        self.core.last_cooling_rtf
    }

    /// The inner cooler's minimum outdoor temperature for compressor cooling.
    pub(super) fn cooling_min_oat_c(&self) -> f64 {
        self.core.min_oat_cooling_c
    }
}

impl RoomAC {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        Self {
            core: CoolingCore::new(config, true),
        }
    }
}

impl Equipment for AirConditioner {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        Some(self.core.hvac.config.design_airflow_m3_s)
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.core.hvac.config.design_airflow_m3_s = airflow_m3_s;
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        Some(self.core.hvac.shared_airflow_info())
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.core.hvac.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
        Some(self.core.hvac.uses_load_to_setpoint_control())
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        crate::validate_equipment_signal(self, signal)
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        Some(self.core.hvac_controller())
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        self.core.prepare_hvac_controller_update(update)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        self.core.apply_hvac_controller(update)
    }

    fn supports_duct_sealing(&self) -> bool {
        self.core.hvac.supports_duct_sealing()
    }

    fn duct_distribution(&self) -> Option<hares_types::ResolvedDuctDistribution> {
        self.core.hvac.duct_distribution()
    }

    fn prepare_duct_sealing_update(
        &self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<hares_types::ResolvedDuctDistribution> {
        self.core.hvac.prepare_duct_sealing_update(update)
    }

    fn apply_duct_sealing(
        &mut self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<bool> {
        let changed = self.core.hvac.apply_duct_sealing_update(update)?;
        if changed {
            // Central and room air conditioners always declare humidity ports:
            // both write latent coil moisture on every served cooling step.
            self.core
                .hvac
                .rebuild_thermal_ports(&mut self.core.ports, true);
        }
        Ok(changed)
    }

    fn hvac_sequence_rank(&self) -> Option<u32> {
        self.core.hvac.hvac_sequence_rank()
    }

    fn hvac_is_backup(&self) -> bool {
        self.core.hvac.hvac_is_backup()
    }

    fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.core.hvac.set_sequential_allocation_mode(enabled);
    }

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.core.hvac.set_duct_step_context(ctx);
    }

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.core.reset_stochastic_state();
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        self.core.hvac.schedule_column_indices()
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        Ok(self.core.hvac.remap_schedule_columns(remaps))
    }

    fn checkpoint_version() -> u32 {
        AC_CHECKPOINT_VERSION
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.core.descriptor
    }

    fn rename(&mut self, name: String) {
        self.core.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.core.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.core.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.core.init(config, env)
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.core.prepare_control(env)
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.core.update_control(env)
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.core.step(env, dt, ports)
    }

    fn telemetry(&self) -> &Telemetry {
        &self.core.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core.core_output
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        Some(self.core.hvac.thermostat_fsm.thermostat.band_class)
    }

    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        Some(hares_types::ThermostatAxes::One(
            hares_types::ThermostatAxis::Cooling,
        ))
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        Some(self.core.thermostat_setpoint_state())
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        // Primary component: the compressor (class default pf 0.96, or a user
        // "zip" override). The fan component ZIP is secondary.
        Some(self.core.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.core.last_nominal_draw_w
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        self.core.save_state()
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        self.core.save_rollback_state()
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        self.core.rollback_state(state)
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        self.core.load_state(state)
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        self.core.apply_signal(signal)
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        self.core.ideal_target()
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        self.core.preview_hvac_call(env)
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        self.core
            .ideal_capacity_has_delivery(env, target_c, solved_capacity_w)
    }

    fn refresh_ideal_capacity_staging(&mut self, env: &EnvironmentState) {
        self.core.refresh_ideal_capacity_staging(env);
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        self.core.resolved_cooling_parameters()
    }

    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        let ideal_capacity_unsolved_steps =
            std::mem::take(&mut self.core.ideal_capacity_unsolved_steps);
        EquipmentHealthCounts {
            curve_index_clamps: self.core.hvac.take_biquadratic_clamp_count(),
            cross_tier_deadband_events: self.core.hvac.take_cross_tier_deadband_count(),
            ideal_capacity_unsolved_steps,
            ..Default::default()
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        self.core.hvac.take_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        self.core.capture_continuity_state()
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        self.core.apply_continuity_state(state)
    }
}

impl Equipment for RoomAC {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        Some(self.core.hvac.config.design_airflow_m3_s)
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.core.hvac.config.design_airflow_m3_s = airflow_m3_s;
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        Some(self.core.hvac.shared_airflow_info())
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.core.hvac.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
        Some(self.core.hvac.uses_load_to_setpoint_control())
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        crate::validate_equipment_signal(self, signal)
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        Some(self.core.hvac_controller())
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        self.core.prepare_hvac_controller_update(update)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        self.core.apply_hvac_controller(update)
    }

    fn supports_duct_sealing(&self) -> bool {
        self.core.hvac.supports_duct_sealing()
    }

    fn duct_distribution(&self) -> Option<hares_types::ResolvedDuctDistribution> {
        self.core.hvac.duct_distribution()
    }

    fn prepare_duct_sealing_update(
        &self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<hares_types::ResolvedDuctDistribution> {
        self.core.hvac.prepare_duct_sealing_update(update)
    }

    fn apply_duct_sealing(
        &mut self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<bool> {
        let changed = self.core.hvac.apply_duct_sealing_update(update)?;
        if changed {
            // Central and room air conditioners always declare humidity ports:
            // both write latent coil moisture on every served cooling step.
            self.core
                .hvac
                .rebuild_thermal_ports(&mut self.core.ports, true);
        }
        Ok(changed)
    }

    fn hvac_sequence_rank(&self) -> Option<u32> {
        self.core.hvac.hvac_sequence_rank()
    }

    fn hvac_is_backup(&self) -> bool {
        self.core.hvac.hvac_is_backup()
    }

    fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.core.hvac.set_sequential_allocation_mode(enabled);
    }

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.core.hvac.set_duct_step_context(ctx);
    }

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.core.reset_stochastic_state();
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        self.core.hvac.schedule_column_indices()
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        Ok(self.core.hvac.remap_schedule_columns(remaps))
    }

    fn checkpoint_version() -> u32 {
        AC_CHECKPOINT_VERSION
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.core.descriptor
    }

    fn rename(&mut self, name: String) {
        self.core.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.core.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.core.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.core.init(config, env)
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.core.prepare_control(env)
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.core.update_control(env)
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.core.step(env, dt, ports)
    }

    fn telemetry(&self) -> &Telemetry {
        &self.core.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core.core_output
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        Some(self.core.hvac.thermostat_fsm.thermostat.band_class)
    }

    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        Some(hares_types::ThermostatAxes::One(
            hares_types::ThermostatAxis::Cooling,
        ))
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        Some(self.core.thermostat_setpoint_state())
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        // Primary component: the compressor (class default pf 0.96, or a user
        // "zip" override). The fan component ZIP is secondary.
        Some(self.core.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.core.last_nominal_draw_w
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        self.core.save_state()
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        self.core.save_rollback_state()
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        self.core.rollback_state(state)
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        self.core.load_state(state)
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        self.core.apply_signal(signal)
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        self.core.ideal_target()
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        self.core.preview_hvac_call(env)
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        self.core
            .ideal_capacity_has_delivery(env, target_c, solved_capacity_w)
    }

    fn refresh_ideal_capacity_staging(&mut self, env: &EnvironmentState) {
        self.core.refresh_ideal_capacity_staging(env);
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        self.core.resolved_cooling_parameters()
    }

    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        let ideal_capacity_unsolved_steps =
            std::mem::take(&mut self.core.ideal_capacity_unsolved_steps);
        EquipmentHealthCounts {
            curve_index_clamps: self.core.hvac.take_biquadratic_clamp_count(),
            cross_tier_deadband_events: self.core.hvac.take_cross_tier_deadband_count(),
            ideal_capacity_unsolved_steps,
            ..Default::default()
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        self.core.hvac.take_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        self.core.capture_continuity_state()
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        self.core.apply_continuity_state(state)
    }
}

impl CoolingCore {
    fn supports_remote_dr(&self) -> bool {
        self.descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE)
    }

    pub(super) fn hvac_controller(&self) -> ResolvedHvacController {
        self.hvac.hvac_controller()
    }

    pub(super) fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        self.hvac
            .prepare_hvac_controller_update(update, self.supports_remote_dr())
    }

    pub(super) fn apply_hvac_controller(
        &mut self,
        update: HvacControllerUpdate,
    ) -> crate::Result<bool> {
        self.hvac
            .apply_hvac_controller(update, self.supports_remote_dr())
    }

    /// The electrical bus this core is wired to, read from its electrical
    /// port declaration. `BusId::MAIN` when it declares no bus. Mirrors
    /// [`crate::Equipment::electrical_bus_id`] for the inner core, which is
    /// not itself an `Equipment`.
    pub(super) fn electrical_bus_id(&self) -> hares_types::BusId {
        self.ports
            .iter()
            .find_map(|decl| decl.electrical_bus_id)
            .unwrap_or(hares_types::BusId::MAIN)
    }

    /// The cooling setpoint tiers this core's thermostat holds, with its
    /// demand-response offset composed onto the current effective tier,
    /// mirroring the dispatch path's `effective_setpoints().cooling_c +
    /// dr_setpoint_offset_c`. Mirrors
    /// [`crate::Equipment::thermostat_setpoint_state`] for the inner core,
    /// which is not itself an `Equipment`.
    pub(super) fn thermostat_setpoint_state(&self) -> ThermostatSetpointState {
        self.hvac.thermostat_fsm.setpoint_state(
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Cooling),
            DrSetpoint::on_effective_tier(
                hares_types::ThermostatAxis::Cooling,
                self.dr_setpoint_offset_c,
            ),
        )
    }

    /// The resolved cooling parameters the physics steps with: the rated
    /// capacity and EIR of the full-load top stage (the ladder's maximum
    /// delivery point) and the rated SHR the per-stage coil Ao and the
    /// `rated_latent_w` diagnostic read.
    fn resolved_cooling_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "rated_capacity_w",
                self.hvac
                    .config
                    .cooling_capacities_w
                    .last()
                    .copied()
                    .unwrap_or_default(),
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "rated_eir",
                self.hvac
                    .config
                    .eir_by_stage
                    .last()
                    .copied()
                    .unwrap_or_default(),
                hares_types::Unit::Dimensionless,
            ),
            hares_types::ResolvedParameter::new(
                "rated_shr",
                self.rated_shr,
                hares_types::Unit::Fraction,
            ),
        ]
    }

    fn select_variable_speed_cooling(
        &mut self,
        requested_capacity_fraction: f64,
    ) -> SpeedSelection {
        // The fractions read through the runtime's cache (config-frozen
        // data; see HvacEquipment::cooling_capacity_fractions_cached), so
        // the per-step selection allocates nothing.
        let cap_fracs = self.hvac.cooling_capacity_fractions_cached();
        if cap_fracs.is_empty() {
            let selection = SpeedSelection {
                speed_index: 0,
                speed_frac: 0.0,
                part_load_ratio: 0.0,
            };
            self.hvac.runtime.last_speed_index = selection.speed_index;
            self.hvac.runtime.last_speed_frac = selection.speed_frac;
            return selection;
        }
        if cap_fracs.len() == 1 {
            let lf = requested_capacity_fraction.clamp(0.0, 1.0);
            let selection = SpeedSelection {
                speed_index: 0,
                speed_frac: 0.0,
                part_load_ratio: lf,
            };
            self.hvac.runtime.last_speed_index = selection.speed_index;
            self.hvac.runtime.last_speed_frac = selection.speed_frac;
            return selection;
        }
        let selection = interpolate_speed_stages(requested_capacity_fraction, cap_fracs, true);
        self.hvac.runtime.last_speed_index = selection.speed_index;
        self.hvac.runtime.last_speed_frac = selection.speed_frac;
        selection
    }

    fn variable_speed_point(&self, selection: SpeedSelection) -> (f64, f64, f64) {
        let stage_capacity_w =
            if self.hvac.config.cooling_capacities_w.len() > 1 && selection.speed_frac > 0.0 {
                self.hvac.interpolated_capacity(
                    &self.hvac.config.cooling_capacities_w,
                    selection.speed_index,
                    selection.speed_frac,
                )
            } else if self.hvac.config.cooling_capacities_w.len() == 1 {
                self.hvac
                    .config
                    .cooling_capacities_w
                    .first()
                    .copied()
                    .unwrap_or_default()
            } else {
                HvacEquipment::capacity_at_stage(
                    &self.hvac.config.cooling_capacities_w,
                    selection.speed_index,
                )
            };
        let stage_eir =
            if self.hvac.config.cooling_capacities_w.len() > 1 && selection.speed_frac > 0.0 {
                self.hvac
                    .interpolated_eir(selection.speed_index, selection.speed_frac)
            } else {
                self.hvac.eir_at_stage(selection.speed_index)
            };
        let part_load_ratio = if self.hvac.config.cooling_capacities_w.len() == 1
            || (selection.speed_index == 0
                && selection.speed_frac == 0.0
                && selection.part_load_ratio < 1.0)
        {
            selection.part_load_ratio.clamp(0.0, 1.0)
        } else {
            1.0
        };
        (stage_capacity_w, stage_eir, part_load_ratio)
    }

    fn new(config: EquipmentConfig, is_room_ac: bool) -> Self {
        let zone = constructor_zone_id(&config);
        let equipment_type = if is_room_ac {
            "Room AC"
        } else {
            "Air Conditioner"
        };

        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::HVAC_COOLING,
                equipment_type: Cow::Borrowed(equipment_type),
                zone,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Thermal,
                control_capabilities: ControlCapabilities::THERMAL_SETPOINT
                    | ControlCapabilities::THERMAL_SETPOINT_DELTA
                    | ControlCapabilities::DUTY_CYCLE
                    | ControlCapabilities::LOAD_FRACTION
                    | ControlCapabilities::POWER_LIMIT
                    | ControlCapabilities::MODE_OVERRIDE
                    | ControlCapabilities::DEMAND_RESPONSE
                    | ControlCapabilities::IDEAL_CAPACITY
                    | ControlCapabilities::MAX_CAPACITY_FRACTION
                    | ControlCapabilities::NON_HVAC_ZONE_INPUT,
                core_capabilities: CoreCapabilities::ELECTRIC
                    | CoreCapabilities::HAS_MODE
                    | CoreCapabilities::THERMAL
                    | CoreCapabilities::HAS_SPEED
                    | CoreCapabilities::HAS_SETPOINT
                    | CoreCapabilities::HAS_COP
                    | CoreCapabilities::REACTIVE,
                telemetry_fields: telemetry_fields(),
                zone_type: None,
            },
            ports: served_zone_ports(&[PortDeclaration::electrical()], zone, true),
            telemetry: default_telemetry(),
            core_output: CoreOutput::default(),
            hvac: HvacEquipment::new(HvacEquipmentType::AcCooler, zone),
            operating_mode: OperatingMode::Off,
            source_temp: SourceTemperature::OutdoorAir,
            run_time_s: 0.0,
            cycle_on_steps: 0,
            cycle_off_steps: 0,
            crankcase_heater_on: false,
            crankcase_heater_w: 0.0,
            crankcase_rated_w: DEFAULT_CRANKCASE_HEATER_W,
            crankcase_threshold_c: DEFAULT_CRANKCASE_HEATER_THRESHOLD_C,
            crankcase_capacity_curve: None,
            last_cooling_rtf: 0.0,
            last_compressor_w: 0.0,
            last_nominal_draw_w: None,
            flow_fraction_correction: 1.0,
            coil_ao_by_stage: vec![10.0],
            is_room_ac,
            rated_shr: 0.75,
            stage_shrs: vec![],
            last_adp_c: 0.0,
            last_bypass_factor: 0.0,
            min_oat_cooling_c: -25.0,
            cooling_oat_locked_out: false,
            economizer: None,
            damper_position_fraction: 0.0,
            economizer_oa_flow_m3_s: 0.0,
            economizer_free_cooling_w: 0.0,
            use_ideal: false,
            ideal_capacity_w: 0.0,
            ideal_capacity_signal_arrived: false,
            ideal_capacity_unsolved_steps: 0,
            preview_thermostat_mode: None,
            step_cooling_call: false,
            ctrl_duty_cycle: 1.0,
            ctrl_power_limit_w: f64::INFINITY,
            ctrl_mode_override: None,
            ctrl_load_fraction: 1.0,
            dr_setpoint_offset_c: 0.0,
            dr_load_fraction: 1.0,
            dr_duty_cycle: 1.0,
            dr_duration_remaining_s: None,
            dr_level: DRLevel::Normal,
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            fan_zip: hares_physics::zip::ZipLoad::constant_power(),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            fan_zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            telemetry_caches: AcTelemetryCaches::default(),
            ideal_stage_cache: std::sync::Mutex::new(None),
        }
    }

    fn clear_ideal_stage_cache(cache: &mut std::sync::Mutex<Option<CachedIdealStageEvaluation>>) {
        *cache
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    pub(super) fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::continuity::capture(
            &self.hvac.thermostat_fsm,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Cooling),
        ))
    }

    pub(super) fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        super::continuity::apply_and_publish(
            super::continuity::ContinuityOwner::HvacEquipment(&mut self.hvac),
            state,
            &self.descriptor,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Cooling),
            &mut self.core_output,
            &mut self.telemetry,
            |fsm, telemetry| {
                self.operating_mode = OperatingMode::Off;
                self.run_time_s = 0.0;
                self.cycle_on_steps = 0;
                self.cycle_off_steps = 0;
                self.crankcase_heater_on = false;
                self.crankcase_heater_w = 0.0;
                self.last_cooling_rtf = 0.0;
                self.last_compressor_w = 0.0;
                self.last_nominal_draw_w = None;
                self.last_adp_c = 0.0;
                self.last_bypass_factor = 0.0;
                self.cooling_oat_locked_out = false;
                self.damper_position_fraction = 0.0;
                self.economizer_oa_flow_m3_s = 0.0;
                self.economizer_free_cooling_w = 0.0;
                self.use_ideal = false;
                self.ideal_capacity_w = 0.0;
                self.ideal_capacity_signal_arrived = false;
                self.preview_thermostat_mode = None;
                self.step_cooling_call = false;
                self.ctrl_load_fraction = 1.0;
                self.ctrl_duty_cycle = 1.0;
                self.ctrl_power_limit_w = f64::INFINITY;
                self.ctrl_mode_override = None;
                self.dr_setpoint_offset_c = 0.0;
                self.dr_load_fraction = 1.0;
                self.dr_duty_cycle = 1.0;
                self.dr_duration_remaining_s = None;
                self.dr_level = DRLevel::Normal;
                telemetry.unregister(tk::SHR);
                Self::clear_ideal_stage_cache(&mut self.ideal_stage_cache);
                fsm.effective_setpoints().cooling_c
            },
        )
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.hvac.init(config, env)?;

        if self.is_room_ac {
            if self.hvac.config.speed_control_mode != SpeedControlMode::SingleSpeed {
                return Err(HaresError::Equipment(
                    "Room AC supports only single-speed mode".to_string(),
                ));
            }
            self.hvac.config.speed_control_mode = SpeedControlMode::SingleSpeed;
            self.hvac.config.duct_dse = 1.0;
            self.hvac.config.duct_zone_id = None;
        } else if config.raw_data().is_some() {
            self.hvac.config.duct_zone_id =
                super::helpers::parse_zone_id_key(config, "duct_zone_id")?;
        }

        self.init_from_typed(config, env)?;

        self.preview_thermostat_mode = None;
        self.step_cooling_call = false;
        Self::clear_ideal_stage_cache(&mut self.ideal_stage_cache);
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn init_from_typed(
        &mut self,
        config: &EquipmentConfig,
        _env: &EnvironmentState,
    ) -> crate::Result<()> {
        if self.is_room_ac {
            let cfg = config.require_typed::<RoomAcConfig>("Room AC")?;
            cfg.validate()?;

            self.hvac.config.cooling_capacities_w = vec![cfg.capacity_w];

            self.hvac.config.eir_by_stage = vec![cfg.eir];

            // Room AC nameplate EER/CEER ratings already include the
            // evaporator and condenser fan power, so an absent override
            // carries no separate blower draw; an explicit SI value wins.
            // Assigned unconditionally so re-initialization clears any prior
            // override.
            self.hvac.config.fan_power_w_per_m3_s = cfg.fan_power_w_per_m3_s.unwrap_or(0.0);

            self.hvac.config.airflow_m3_s_per_w = cfg
                .airflow_m3_s_per_w
                .unwrap_or(super::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W);
            let own_max_airflow_m3_s = cfg.capacity_w * self.hvac.config.airflow_m3_s_per_w;
            self.hvac.config.configured_design_airflow_m3_s = cfg.design_airflow_m3_s;
            self.hvac.config.own_max_airflow_m3_s = own_max_airflow_m3_s;
            self.hvac.config.design_airflow_m3_s = super::core_config::resolve_design_airflow_m3_s(
                config.name.as_str(),
                cfg.design_airflow_m3_s,
                own_max_airflow_m3_s,
            )?;
            self.hvac.init_duct_distribution(
                &crate::DuctConfig::default(),
                &super::duct_distribution::DuctDistributionInputs {
                    season: super::duct_distribution::DuctSeason::Cooling,
                    capacity_w: cfg.capacity_w,
                    fan_flow_m3_s: self.hvac.config.design_airflow_m3_s,
                    n_speeds: 1,
                    capacity_low_w: None,
                    fan_flow_low_m3_s: None,
                    is_heat_pump: false,
                },
            )?;
            self.hvac.disable_duct_sealing();
            let default_shr = super::hvac_core::derive_default_shr(
                Some(self.hvac.config.airflow_m3_s_per_w),
                Some(cfg.capacity_w),
                true,
            );
            if cfg.shr.is_none() {
                tracing::debug!(
                    equipment_name = %config.name,
                    shr = default_shr,
                    airflow_m3_s_per_w = self.hvac.config.airflow_m3_s_per_w,
                    capacity_w = cfg.capacity_w,
                    "Room AC derived default SHR from EnergyPlus auto-sizing formula"
                );
            }
            self.rated_shr = cfg.shr.unwrap_or(default_shr).clamp(0.0, 1.0);
            // PLF cycling degradation coefficient from the explicit override
            // or the SEER-equivalent rating.
            // EnergyPlus `StandardRatings.cc:177–180`: SEER2 Cd=0.20.
            // OCHRE `utils/equipment.py:470–500` `calc_c_d`: same threshold table.
            // NOT derived from `cfg.startup_cd` — startup ramp is a separate
            // physical phenomenon (Winkler 2011) with its own opt-in Cd.
            let plf_cd = cfg.derived_plf_cd().unwrap_or(0.20);
            self.hvac.runtime.plf_cooling_degradation_coeff = plf_cd;
            self.hvac.runtime.startup.c_d = cfg.startup_cd.unwrap_or(DEFAULT_STARTUP_CD);
            if cfg.startup_cd.is_none() {
                tracing::debug!(
                    equipment_name = %config.name,
                    plf_cd,
                    explicit_override = cfg.plf_cd.is_some(),
                    "Room AC resolved PLF cycling degradation coefficient"
                );
            }
            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    equipment_name = %config.name,
                    plf_cd,
                    startup_cd = self.hvac.runtime.startup.c_d,
                    is_room_ac = true,
                    "Room AC init: PLF degradation Cd (AHRI 210/240) and startup ramp Cd (Winkler 2011)"
                );
            }
        } else {
            let cfg = config.require_typed::<CentralAirConditionerConfig>("Air Conditioner")?;
            cfg.validate()?;

            self.hvac.config.cooling_capacities_w = if let Some(stages) = &cfg.stage_capacities_w {
                stages.clone()
            } else if cfg.system_type.as_deref() == Some("mini-split") {
                // A mini-split whose rating kind has no stage-table match
                // builds its cooling fallback ladder from the shipped
                // `MSHP Cooler` ratios according to its declared speed-control
                // mode, the same shared ladder the inspection surface reads.
                let ratios = mini_split_fallback_capacity_ratios(
                    false,
                    cfg.cooling_speed_control_mode().declared_stage_count(),
                    None,
                );
                ratios.iter().map(|ratio| cfg.capacity_w * ratio).collect()
            } else {
                vec![cfg.capacity_w]
            };

            let default_eir = cfg.eir;
            let stage_count = self.hvac.config.cooling_capacities_w.len();

            self.hvac.config.eir_by_stage = if let Some(stages) = &cfg.stage_eirs {
                stages.clone()
            } else {
                vec![default_eir; stage_count]
            };

            if self.hvac.config.cooling_capacities_w.len() != self.hvac.config.eir_by_stage.len() {
                return Err(HaresError::Equipment(
                    "cooling capacity and EIR stage counts must match".to_string(),
                ));
            }

            if let Some(r) = cfg.charge_defect_ratio {
                super::hvac_core::apply_charge_defect_correction(
                    &mut self.hvac.config.cooling_capacities_w,
                    &mut self.hvac.config.eir_by_stage,
                    r,
                );
            }

            if let Some(airflow_m3_s_per_w) = cfg.airflow_m3_s_per_w {
                self.hvac.config.airflow_m3_s_per_w = airflow_m3_s_per_w;
            }

            let rated_cap = self
                .hvac
                .config
                .cooling_capacities_w
                .last()
                .copied()
                .unwrap_or(0.0);
            let fan_flow = self.hvac.config.airflow_m3_s_per_w * rated_cap;
            let own_max_airflow_m3_s = self
                .hvac
                .config
                .cooling_capacities_w
                .iter()
                .copied()
                .fold(0.0, f64::max)
                * self.hvac.config.airflow_m3_s_per_w;
            self.hvac.config.configured_design_airflow_m3_s = cfg.design_airflow_m3_s;
            self.hvac.config.own_max_airflow_m3_s = own_max_airflow_m3_s;
            self.hvac.config.design_airflow_m3_s = super::core_config::resolve_design_airflow_m3_s(
                config.name.as_str(),
                cfg.design_airflow_m3_s,
                own_max_airflow_m3_s,
            )?;
            let n_speeds = self.hvac.config.cooling_capacities_w.len().min(255) as u8;
            let cap_low = (n_speeds > 1)
                .then(|| self.hvac.config.cooling_capacities_w.first().copied())
                .flatten();
            let flow_low = cap_low.map(|c| self.hvac.config.airflow_m3_s_per_w * c);
            self.hvac.init_duct_distribution(
                &cfg.duct,
                &super::duct_distribution::DuctDistributionInputs {
                    season: super::duct_distribution::DuctSeason::Cooling,
                    capacity_w: rated_cap,
                    fan_flow_m3_s: fan_flow,
                    n_speeds,
                    capacity_low_w: cap_low,
                    fan_flow_low_m3_s: flow_low,
                    is_heat_pump: false,
                },
            )?;
            if cfg.system_type.as_deref() == Some("mini-split") {
                self.hvac.disable_duct_sealing();
            }

            // Fan-specific power is normalized to the primary-stage maximum
            // airflow, sized after the stage table above is final: OCHRE's
            // fan power per unit flow divides by
            // `rated_flow_rate = max(flow_rate_list)` with the flow rates
            // derived from the per-stage capacities (HVAC.py:126-150), so the
            // declared fan power (HPXML FanPowerWatts, OCHRE's "Rated
            // Auxiliary Power (W)") is the max-stage fan power. The heater's
            // init applies the same rule to its side; without it the declared
            // raw watts are dead input and the fan runs the per-m3s default.
            if let Some(fan_power_w) = cfg.fan_power_w {
                self.hvac.config.fan_power_w_per_m3_s = if own_max_airflow_m3_s > 0.0 {
                    fan_power_w.max(0.0) / own_max_airflow_m3_s
                } else {
                    0.0
                };
            }

            let speed_mode = cfg.cooling_speed_control_mode();
            self.hvac.config.speed_control_mode = speed_mode;

            let default_shr = super::hvac_core::derive_default_shr(
                Some(self.hvac.config.airflow_m3_s_per_w),
                Some(rated_cap),
                false,
            );
            if cfg.shr.is_none() {
                tracing::debug!(
                    equipment_name = %config.name,
                    shr = default_shr,
                    airflow_m3_s_per_w = self.hvac.config.airflow_m3_s_per_w,
                    capacity_w = rated_cap,
                    "Central AC derived default SHR from EnergyPlus auto-sizing formula"
                );
            }
            self.rated_shr = cfg.shr.unwrap_or(default_shr).clamp(0.0, 1.0);

            // Per-stage SHR values if provided.
            self.stage_shrs = cfg.stage_shrs.clone().unwrap_or_default();
            if !self.stage_shrs.is_empty() {
                // AHRI 210/240 rated cooling test conditions correspond to
                // full-load (last stage) operation, not the first/lowest speed,
                // so the rated SHR (the per-stage Ao seed and the
                // `rated_latent_w` diagnostic's baseline) takes the last
                // stage's value.
                self.rated_shr = self.stage_shrs[self.stage_shrs.len() - 1].clamp(0.0, 1.0);
            }

            // PLF cycling degradation coefficient from the explicit override
            // or the speed/SEER-equivalent rating.
            // NOT derived from `cfg.startup_cd` — startup ramp is a separate
            // physical phenomenon (Winkler 2011) with its own opt-in Cd.
            self.hvac.runtime.plf_cooling_degradation_coeff = cfg
                .derived_plf_cd()
                .unwrap_or(DEFAULT_PLF_DEGRADATION_COEFF);
            self.hvac.runtime.startup.c_d = cfg.startup_cd.unwrap_or(DEFAULT_STARTUP_CD);
            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    equipment_name = %config.name,
                    plf_cd = self.hvac.runtime.plf_cooling_degradation_coeff,
                    startup_cd = self.hvac.runtime.startup.c_d,
                    is_central_ac = true,
                    speed_control_mode = ?self.hvac.config.speed_control_mode,
                    "Central AC init: PLF degradation Cd (AHRI 210/240) and startup ramp Cd (Winkler 2011)"
                );
            }

            // The outdoor-air economizer's resolution: the damper's flows
            // (the minimum clamped to its limit, counted), the changeover
            // setpoint, and the lockouts. The damper's outdoor-air flow is
            // the unit's own delivery surface, so a unit whose served zone
            // is not the dwelling's indoor zone would land the damper's
            // load on the wrong zone: a declaration error, not a silent
            // mis-landed load.
            self.economizer = match &cfg.economizer {
                Some(economizer) => {
                    let served = resolve_served_zone(config, self.descriptor.zone)?;
                    let indoor = match config.zone_map.as_ref() {
                        None => None,
                        Some(map) => match map
                            .require(hares_types::ZoneRole::Indoor, "air conditioner economizer")
                        {
                            Ok(indoor) => Some(indoor),
                            Err(hares_types::ZoneMapError::MissingZoneRole { .. }) => None,
                            Err(err) => {
                                return Err(HaresError::Equipment(format!(
                                    "{}: {err}",
                                    self.descriptor.name
                                )));
                            }
                        },
                    };
                    if let Some(indoor) = indoor
                        && served != indoor
                    {
                        return Err(HaresError::Equipment(format!(
                            "{}: the economizer's outdoor-air path lands on the dwelling's \
                             indoor zone; the unit serves zone {} while the indoor zone is {}",
                            self.descriptor.name, served.0, indoor.0
                        )));
                    }
                    let (minimum, design) = economizer.resolved_flows();
                    #[cfg(feature = "observe")]
                    if minimum != economizer.damper.minimum_oa_flow_m3_s {
                        hares_types::clamp_census::record(
                            hares_types::clamp_census::ClampSite::EconomizerDamperLimit,
                        );
                    }
                    Some(ResolvedEconomizer {
                        changeover_setpoint_c: economizer.changeover_setpoint_c,
                        minimum_position_fraction: minimum / design,
                        damper: crate::hvac::oa_damper::OaDamperConfig {
                            minimum_oa_flow_m3_s: minimum,
                            design_oa_flow_m3_s: design,
                            ..economizer.damper.clone()
                        },
                    })
                }
                None => None,
            };
        }

        self.hvac.update_zone_heat_fractions()?;
        self.hvac.rebuild_thermal_ports(&mut self.ports, true);
        self.descriptor.zone = self.hvac.config.zone_id;
        // The biquadratic curve set arrives through the shared loader in
        // `hvac_core::init`; the AC path only fills in its own defaults when
        // the unit declared no curves and has no equipment-type defaults.
        // Explicit `User` curves and the GSHP/WSHP `Default` curves
        // (`GSHP_COOLING_*` / `WSHP_COOLING_*`) are preserved rather than
        // clobbered by the central-AC pair.
        match self.hvac.config.biquadratic_curve_source {
            BiquadraticCurveSource::Identity => {
                self.hvac.config.biquadratic_coeffs = default_cooling_curve_pair(self.is_room_ac);
                self.hvac.config.biquadratic_curve_source = BiquadraticCurveSource::Default;
            }
            BiquadraticCurveSource::User if self.hvac.config.biquadratic_coeffs.len() == 1 => {
                tracing::warn!(
                    equipment_name = %config.name,
                    "Only one biquadratic curve provided; duplicating for both capacity and EIR. \
                     This is likely incorrect."
                );
                self.hvac
                    .config
                    .biquadratic_coeffs
                    .push(self.hvac.config.biquadratic_coeffs[0]);
            }
            BiquadraticCurveSource::User | BiquadraticCurveSource::Default => {}
        }
        self.compute_coil_ao(self.rated_shr)?;

        let (crankcase_rated_w, crankcase_threshold_c, crankcase_capacity_curve) =
            if self.is_room_ac {
                let cfg = config.require_typed::<RoomAcConfig>("Room AC")?;
                (
                    // Room ACs have no crankcase heater per OCHRE convention
                    // (MinisplitAHSPCooler class uses 15 W; window/room ACs use 0 W).
                    // Default to 0.0 W, not the central-AC default of 50 W.
                    cfg.crankcase_heater_w.unwrap_or(0.0),
                    cfg.crankcase_heater_threshold_c
                        .unwrap_or(DEFAULT_CRANKCASE_HEATER_THRESHOLD_C),
                    cfg.crankcase_capacity_curve_coeffs,
                )
            } else {
                let cfg = config.require_typed::<CentralAirConditionerConfig>("Air Conditioner")?;
                (
                    cfg.crankcase_heater_w.unwrap_or(DEFAULT_CRANKCASE_HEATER_W),
                    cfg.crankcase_heater_threshold_c
                        .unwrap_or(DEFAULT_CRANKCASE_HEATER_THRESHOLD_C),
                    cfg.crankcase_capacity_curve_coeffs,
                )
            };
        self.crankcase_rated_w = crankcase_rated_w;
        self.crankcase_threshold_c = crankcase_threshold_c;
        self.crankcase_capacity_curve = crankcase_capacity_curve;

        // Minimum OAT lockout for cooling compressor operation.
        // EnergyPlus `DXCoils.cc:731`: `minOATCompDXCooling = -25.0`.
        self.min_oat_cooling_c = if self.is_room_ac {
            let cfg = config.require_typed::<RoomAcConfig>("Room AC")?;
            cfg.min_oat_compressor_cooling_c
                .unwrap_or(DEFAULT_MIN_OAT_COMPRESSOR_COOLING_C)
        } else {
            let cfg = config.require_typed::<CentralAirConditionerConfig>("Air Conditioner")?;
            cfg.min_oat_compressor_cooling_c
                .unwrap_or(DEFAULT_MIN_OAT_COMPRESSOR_COOLING_C)
        };

        self.operating_mode = OperatingMode::Off;
        self.run_time_s = 0.0;
        self.cycle_on_steps = 0;
        self.cycle_off_steps = 0;
        self.crankcase_heater_on = false;
        self.crankcase_heater_w = 0.0;
        self.last_cooling_rtf = 0.0;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        // The condenser fan's reactive row takes the `secondary_pf.fan`
        // override (only `pf` changes); its real response keeps evaluating
        // the physical `FAN_MOTOR_ZIP` row.
        let fan_pf = if self.is_room_ac {
            config
                .require_typed::<RoomAcConfig>("Room AC")?
                .secondary_pf
                .and_then(|pf| pf.fan)
        } else {
            config
                .require_typed::<CentralAirConditionerConfig>("Air Conditioner")?
                .secondary_pf
                .and_then(|pf| pf.fan)
        };
        self.fan_zip = super::reactive::secondary_motor_zip(
            &self.zip,
            super::reactive::secondary_motor_zip_with_pf(super::reactive::FAN_MOTOR_ZIP, fan_pf),
        );
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.fan_zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.fan_zip.pf);
        self.telemetry = default_telemetry();
        register_ebm_telemetry_keys(&mut self.telemetry);
        // Per-stage SHR telemetry for diagnostic CSV output.
        // Gated on `observe` feature — these channels are diagnostic-only and
        // document which SEER-scaled SHR profile was applied to each cooler
        // instance, enabling verification that distinct SHR profiles are in
        // use across SEER tiers. Registered here, after the telemetry reset
        // above, via insert() so the keys exist before any Telemetry::set
        // call (an unknown key latches a typed error surfaced at the end of
        // the step). The descriptor's declared
        // telemetry fields are rebuilt to include the per-stage channels so
        // the descriptor contract (telemetry key count == declared field
        // count) holds; rebuilding from the base list keeps re-init
        // idempotent.
        #[cfg(feature = "observe")]
        {
            self.descriptor.telemetry_fields = telemetry_fields();
            for (i, shr) in self.stage_shrs.iter().enumerate() {
                self.telemetry.insert(format!("cooler_shr_stage_{i}"), *shr);
                self.descriptor.telemetry_fields.push(TelemetryField::ratio_owned(
                    format!("cooler_shr_stage_{i}"),
                    format!(
                        "Rated sensible heat ratio applied to cooling speed stage {i} (diagnostic)"
                    ),
                ));
            }
            for (i, ao) in self.coil_ao_by_stage.iter().enumerate() {
                self.telemetry.insert(format!("cooler_ao_stage_{i}"), *ao);
                self.descriptor.telemetry_fields.push(TelemetryField::quantity_owned(
                    format!("cooler_ao_stage_{i}"),
                    hares_types::Unit::KilogramPerSecond,
                    hares_types::AcrossHomes::Sum,
                    hares_types::Aggregation::Mean,
                    hares_types::Sampling::IntervalMean,
                    format!(
                        "Coil Ao factor (apparent UA/cp) for cooling speed stage {i} (diagnostic)"
                    ),
                ));
            }
            self.telemetry
                .insert("rated_shr".to_string(), self.rated_shr);
            self.descriptor.telemetry_fields.push(TelemetryField::ratio(
                "rated_shr",
                "Rated sensible heat ratio at AHRI full-load conditions (the per-stage \
                 coil Ao seed when no per-stage SHRs are declared)",
            ));
            let rated_cap_w = self
                .hvac
                .config
                .cooling_capacities_w
                .last()
                .copied()
                .unwrap_or(0.0);
            let rated_latent_w = rated_cap_w * (1.0 - self.rated_shr);
            self.telemetry
                .insert("rated_latent_w".to_string(), rated_latent_w);
            self.descriptor
                .telemetry_fields
                .push(TelemetryField::power_w(
                    "rated_latent_w",
                    "Rated latent capacity (W) at AHRI full-load conditions from the \
                     rated SHR and top-stage capacity (diagnostic)",
                ));
        }

        // The economizer's damper surface, registered only when the unit
        // declares an economizer: the keys exist before any set call (an
        // unknown key latches a typed error surfaced at the end of the
        // step), the descriptor's declared telemetry fields carry them so
        // the descriptor contract (telemetry key count == declared field
        // count) holds, and an unconfigured unit's key set, and its
        // frames, stay exactly a damper-free unit's. Placed after the
        // observe-gated diagnostics block above, whose telemetry-fields
        // rebuild would otherwise wipe the declaration.
        if self.economizer.is_some() {
            self.telemetry
                .insert(tk::ECONOMIZER_OA_DAMPER_POSITION, 0.0);
            self.telemetry.insert(tk::ECONOMIZER_OA_FLOW_M3_S, 0.0);
            self.telemetry.insert(tk::ECONOMIZER_FREE_COOLING_W, 0.0);
            self.descriptor
                .telemetry_fields
                .push(TelemetryField::ratio(
                    tk::ECONOMIZER_OA_DAMPER_POSITION,
                    "Outdoor-air damper position as the fraction of the design (full-open) flow; the minimum position is the IAQ floor",
                ));
            self.descriptor
                .telemetry_fields
                .push(TelemetryField::quantity_owned(
                    tk::ECONOMIZER_OA_FLOW_M3_S.to_string(),
                    hares_types::Unit::CubicMeterPerSecond,
                    hares_types::AcrossHomes::Sum,
                    hares_types::Aggregation::Mean,
                    hares_types::Sampling::IntervalMean,
                    "Outdoor-air damper flow the fan passes (m3/s)".to_string(),
                ));
            self.descriptor
                .telemetry_fields
                .push(TelemetryField::power_w(
                    tk::ECONOMIZER_FREE_COOLING_W,
                    "Free-cooling credit: the outdoor air's sensible cooling by which the DX stage load is reduced",
                ));
        }
        self.core_output = CoreOutput::default();

        let n_speeds = self
            .hvac
            .config
            .cooling_capacities_w
            .len()
            .max(self.hvac.config.heating_capacities_w.len());
        HvacEquipment::validate_stage_triple_curve_count(
            &self.hvac.config.cap_ff_coeffs,
            n_speeds,
            "cap_ff_coeffs",
        )?;
        HvacEquipment::validate_stage_triple_curve_count(
            &self.hvac.config.eir_ff_coeffs,
            n_speeds,
            "eir_ff_coeffs",
        )?;
        if let Some(ref curves) = self.hvac.config.eir_plr_coefficients {
            HvacEquipment::validate_stage_triple_curve_count(
                curves,
                n_speeds,
                "eir_plr_coefficients",
            )?;
        }
        HvacEquipment::validate_biquadratic_curve_count(
            self.hvac.config.biquadratic_coeffs.len(),
            n_speeds,
        )?;

        Ok(())
    }

    /// Rewinds the thermostat's schedule setpoint sources to their seeds and
    /// drops the transient mode preview: the warm-up boundary's call, so a
    /// warm-up run leaves no preparation state behind.
    pub(super) fn reset_stochastic_state(&mut self) {
        self.preview_thermostat_mode = None;
        self.step_cooling_call = false;
        Self::clear_ideal_stage_cache(&mut self.ideal_stage_cache);
        self.hvac.reset_stochastic_state();
    }

    /// Resolves the current-step thermostat preview the solver's pre-dispatch
    /// `ideal_target()` reads, without committing any control state.
    ///
    /// The committing pass ([`Self::update_control`]) runs after actor
    /// dispatch; this preparation pass runs before it. It never touches the
    /// economizer's damper or credit accounts, selects a speed stage, or
    /// records `prev_zone_temp_c`, so the pair commits each of those exactly
    /// once per timestep.
    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.preview_thermostat_mode = None;
        self.step_cooling_call = false;
        self.use_ideal = self.hvac.use_ideal_capacity(env);
        let zone_temp_c = self
            .hvac
            .config
            .zone_id
            .and_then(|zone| lookup_zone(env, zone).ok())
            .map(|zone| zone.temperature_c);
        self.refresh_control_forced_off(env, zone_temp_c);

        // A de-energized bus, an unavailable cooling period, a load shed, a
        // forced-off override, or an OAT lockout bypasses thermostat
        // resolution in the committing pass, so preparation has no preview
        // work to do.
        let bus_id = self.electrical_bus_id();
        if !env.grid.bus_energized(bus_id)
            || env.unavailable_periods.zeroes_space_cooling()
            || self.dr_load_fraction <= 0.0
            || self.ctrl_mode_override == Some(OperatingMode::Off)
            || env.weather.outdoor_temp_c < self.min_oat_cooling_c
        {
            return;
        }

        match self.hvac.preview_mode(env) {
            Ok(mode) => {
                self.preview_thermostat_mode = Some(mode);
                self.step_cooling_call = mode == ThermostatMode::Cooling;
            }
            Err(err) => self
                .hvac
                .record_control_error(HaresError::Equipment(format!(
                    "{}: {err}",
                    self.descriptor.name
                ))),
        }
        // `preview_mode` resolved this step's schedule, so the demand-response
        // suppression gate now reads the current cooling setpoint.
        self.refresh_control_forced_off(env, zone_temp_c);
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.preview_thermostat_mode = None;
        self.step_cooling_call = false;

        // A failed preparation pass fails this control pass closed: the
        // error stays parked for `step()` to take, and no schedule, FSM,
        // economizer, or staging state moves.
        if self.hvac.has_control_error() {
            self.hvac.clear_control_preparation();
            self.hvac.runtime.duty_cycle = 0.0;
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }

        self.cooling_oat_locked_out = false;
        self.use_ideal = self.hvac.use_ideal_capacity(env);
        let zone_temp_c = self
            .hvac
            .config
            .zone_id
            .and_then(|zone| lookup_zone(env, zone).ok())
            .map(|zone| zone.temperature_c);
        self.refresh_control_forced_off(env, zone_temp_c);

        // The economizer's damper rests at its minimum position (the IAQ
        // floor) and its flow and credit accounts are empty until this
        // pass's cooling-call decision may open the damper. The early
        // returns below leave the resting state: a unit whose fan is off
        // passes no outdoor air.
        self.damper_position_fraction = self
            .economizer
            .as_ref()
            .map_or(0.0, |econ| econ.minimum_position_fraction);
        self.economizer_oa_flow_m3_s = 0.0;
        self.economizer_free_cooling_w = 0.0;

        // Grid outage: a de-energized bus removes supply power for the
        // compressor and blower - force off before any override handling
        // (WH precedent). Islanded (battery/generator-backed) homes keep an
        // energized bus and are not affected. See docs/outage-behavior.md.
        let bus_id = self.electrical_bus_id();
        if outage_forces_off(&mut self.hvac, env, bus_id)
            || unavailable_period_forces_off(&mut self.hvac, env, false, true)
        {
            self.hvac.clear_control_preparation();
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.operating_mode = OperatingMode::Off;
            self.hvac.update_prev_zone_temp(None);
            return OperatingMode::Off;
        }

        // A unit declared to serve none of its axis load stays in `Standby`:
        // it delivers no cooling and draws no power. The declared fraction no
        // longer scales the served surface, so this gate is the only place
        // the zero-fraction contract is enforced.
        if self.hvac.config.space_fraction <= 0.0 {
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            self.hvac.runtime.duty_cycle = 0.0;
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.operating_mode = OperatingMode::Standby;
            self.hvac.update_prev_zone_temp(None);
            return OperatingMode::Standby;
        }

        // Short-circuit: GridEmergency or explicit Off override.
        if self.dr_load_fraction <= 0.0 || self.ctrl_mode_override == Some(OperatingMode::Off) {
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            self.hvac.runtime.duty_cycle = 0.0;
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }

        // Minimum OAT lockout for cooling compressor operation.
        // EnergyPlus `DXCoils.cc:731, 9536`: compressor is locked out below
        // `minOATCompDXCooling` to prevent liquid slugging and oil foaming.
        self.cooling_oat_locked_out = env.weather.outdoor_temp_c < self.min_oat_cooling_c;
        if self.cooling_oat_locked_out {
            #[cfg(feature = "observe")]
            tracing::debug!(
                outdoor_temp_c = env.weather.outdoor_temp_c,
                min_oat_cooling_c = self.min_oat_cooling_c,
                "Cooling OAT lockout active"
            );
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            self.hvac.runtime.duty_cycle = 0.0;
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.operating_mode = OperatingMode::Off;
            self.hvac.update_prev_zone_temp(None);
            return OperatingMode::Off;
        }

        // A Cooling mode means the thermostat read the served zone, so the
        // zone temperature is available whenever cooling is called for. A
        // thermostat control error is recorded for the following step to
        // fail with, the same contract the heating classes follow.
        let cooling_zone_temp_c = match self.hvac.update_mode(env) {
            Ok(ThermostatMode::Cooling) => self
                .hvac
                .config
                .zone_id
                .and_then(|zone| lookup_zone(env, zone).ok())
                .map(|zone| zone.temperature_c),
            Ok(_) => None,
            Err(err) => {
                self.hvac
                    .record_control_error(HaresError::Equipment(format!(
                        "{}: {err}",
                        self.descriptor.name
                    )));
                None
            }
        };
        self.hvac.record_cross_tier_warning(&self.descriptor.name);
        self.step_cooling_call = cooling_zone_temp_c.is_some();
        if let Some(zone_temp) = cooling_zone_temp_c {
            let base_setpoint = self.hvac.effective_setpoints().cooling_c;
            let setpoint = base_setpoint + self.dr_setpoint_offset_c;

            // When DR raises the effective setpoint above the zone temperature, suppress cooling
            // even though the base thermostat is calling for it. This only applies when the DR
            // offset is active (non-zero) and the zone has cooled below the DR-adjusted threshold.
            let dr_suppressed = self.dr_setpoint_offset_c > 0.0 && zone_temp <= setpoint;
            if dr_suppressed {
                self.hvac.runtime.duty_cycle = 0.0;
                self.hvac.runtime.last_speed_index = 0;
                self.hvac.runtime.last_speed_frac = 0.0;
                self.operating_mode = OperatingMode::Off;
                self.hvac.update_prev_zone_temp(None);
            } else {
                // A latched cooling call commands full-load duty. The
                // variable-speed mode selects its top stage; the other ideal
                // modes leave an arrived request's bracket to the authoritative
                // inversion below, while a starved call selects through its
                // staging rule at full load (part-load ratio 1.0). This duty is
                // the fail-visible starvation fallback and the step's fan and
                // economizer share.
                self.hvac.runtime.duty_cycle = match self.hvac.config.speed_control_mode {
                    SpeedControlMode::VariableSpeedIdeal => {
                        self.select_variable_speed_cooling(1.0).part_load_ratio
                    }
                    _ if self.use_ideal && self.ideal_capacity_signal_arrived => 1.0,
                    _ => {
                        self.hvac
                            .select_speed_with_zone_temp(1.0, Some(zone_temp), false)
                            .part_load_ratio
                    }
                };
                // Record the zone temperature only after speed selection:
                // the `TwoSpeedTime` wrong-way check must read the previous
                // step's zone temperature, not the one being committed now.
                self.hvac.update_prev_zone_temp(Some(zone_temp));
                // The thermostat's latch owns the mode, like the heating
                // arms, until the FSM releases at its own edge. The ideal
                // path's arrived request or its starvation fallback resolves
                // the step's delivery downstream.
                self.operating_mode = OperatingMode::Cooling;
            }
        } else {
            self.hvac.runtime.duty_cycle = 0.0;
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.operating_mode = OperatingMode::Off;
            self.hvac.update_prev_zone_temp(None);
        }

        #[cfg(debug_assertions)]
        {
            assert!(
                self.operating_mode != OperatingMode::Cooling
                    || env.weather.outdoor_temp_c >= self.min_oat_cooling_c,
                "Cooling active when OAT {:.1}°C < min_oat_cooling_c {:.1}°C",
                env.weather.outdoor_temp_c,
                self.min_oat_cooling_c
            );
        }

        // The economizer's changeover: the dry-bulb form over the damper's
        // two positions. The cooling call with the outdoor dry-bulb below
        // the changeover setpoint and no damper lockout opens the damper to
        // its free-cooling position (full open, the design flow); a warm
        // outdoor, a lockout hold or no cooling call rests it at the
        // minimum position (the IAQ floor) with the mechanical cooling
        // running. EnergyPlus' economizer control applies the same shape:
        // the dry-bulb limit above (`MixedAir.cc` `Checksetpoints`, the
        // `TempLim` gate), the cold floor below (the `TempLowLim` gate) and
        // the dew-point ceiling (the `DPTempLim` gate) each drop the damper
        // to `OutAirMinFrac` with the economizer off.
        self.damper_position_fraction =
            self.economizer_damper_position(env, self.operating_mode == OperatingMode::Cooling);

        self.operating_mode
    }

    /// Run one simulation step.
    pub(super) fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let result = self.step_inner(env, dt, ports);
        // Solver capacity, its arrival flag, and LoadFraction belong to this
        // attempted step only. Clear them on failure too, so a tolerated
        // failure cannot extend transient control into the next step.
        self.ideal_capacity_w = 0.0;
        self.ideal_capacity_signal_arrived = false;
        self.ctrl_load_fraction = 1.0;
        result
    }

    fn step_inner(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        if let Some(err) = self.hvac.take_control_error() {
            return Err(err);
        }
        // An arrived zero, wrong-sign, or zero-after-DSE request is an
        // authoritative off step, even though the thermostat's latched call
        // remains Cooling until the FSM releases it. Rest the staging before
        // the off-step bookkeeping so a request that delivers no coil or fan
        // work cannot accumulate compressor runtime, on-cycles, speed dwell,
        // startup state, or an open economizer call.
        if self.operating_mode == OperatingMode::Cooling && self.ideal_request_holds_off() {
            self.rest_staging();
            self.operating_mode = OperatingMode::Off;
        }
        let ebm_window = step_equivalent_battery(&self.hvac, env)?;
        self.crankcase_heater_on = false;
        self.crankcase_heater_w = 0.0;
        // The economizer's per-step state: the position rides the last
        // control pass's decision; the flow and the credit are this step's
        // own accounts and reset before the step recomputes them.
        self.economizer_oa_flow_m3_s = 0.0;
        self.economizer_free_cooling_w = 0.0;
        let bus_id = self.electrical_bus_id();
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the coil, fans, and delivered cooling
        // run for the energized fraction.
        let availability = BusAvailability::of(&env.grid, bus_id);

        // The bus-voltage response resolves before any served write: the
        // compressor and fan thermal-port contributions must carry the same
        // voltage-scaled draw the electrical port and CoreOutput report.
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the compressor motor's draw evaluates the unit
        // row (the recorded Hajagos & Danai compressor row, as fitted) at
        // the ACTUAL bus voltage: its deep-sag elevation is the measured
        // static draw of the family; the blower/condenser fan motors
        // evaluate their own fan-motor row; the crankcase heater is a
        // resistive element and evaluates the impedance share, P = V²/R.
        // The thermal delivery is the equipment's own physics (the COP
        // and capacity curves, voltage-invariant); the control composition
        // acts on the rated draw, and the voltage response multiplies the
        // result (the two multiplications commute).
        let bus_voltage_pu = env.grid.bus_voltage_pu(bus_id);
        let motor_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        // The blower's real response evaluates the physical fan-motor row
        // (the sentinel or not: pf = 0.0 is reactive-only and must never
        // flatten it); the sentinel-substituted `fan_zip` row is the
        // reactive sum's surface only.
        let fan_multiplier = super::reactive::secondary_motor_real_multiplier(
            &super::reactive::FAN_MOTOR_ZIP,
            bus_voltage_pu,
        );
        let v_norm = bus_voltage_pu / self.zip.v0;
        let resistive_multiplier = v_norm * v_norm;

        let mut compressor_w = 0.0;
        let mut fan_w = 0.0;
        let mut sensible_cooling_w = 0.0;
        let mut latent_cooling_w = 0.0;
        let mut economizer_credit_applied_w = 0.0;
        let mut oa_flow_at_fan_duty_m3_s = 0.0;
        let mut effective_load = 1.0;
        let mut thermal_ratio = 1.0;
        let mut cooling_duct_commit: Option<DynamicCoolingCommit> = None;
        let mut cooling_held_off = false;
        let mut duct_runtime_fraction = 0.0;

        let dt_min = dt.as_secs_f64() / 60.0;
        let pre_cooling_run_time_s = self.run_time_s;
        let pre_cooling_on_steps = self.cycle_on_steps;
        let pre_cooling_startup = self.hvac.runtime.startup;
        let pre_cooling_plf = self.hvac.runtime.plf_state;
        if self.operating_mode == OperatingMode::Cooling {
            // The ideal path's starvation census: an ideal step with no
            // capacity signal runs the full-duty fallback (1.0 for every
            // speed mode; variable speed selects the top stage, while discrete
            // modes preserve staging lockouts), so the delivery is unmetered
            // to the zone's need.
            // Counted, never silent: the starvation's cause is a mode flip
            // downstream of the solver-feedback phase, and a rising count is
            // the trace a dispatch-order regression leaves.
            if self.use_ideal && !self.ideal_capacity_signal_arrived {
                self.ideal_capacity_unsolved_steps += 1;
            }
            let perf = self.calculate_performance(env, dt_min)?;
            compressor_w = perf.compressor_w;
            fan_w = perf.fan_w;
            sensible_cooling_w = perf.sensible_cooling_w;
            latent_cooling_w = perf.latent_cooling_w;
            self.hvac.config.shr = perf.shr;
            self.hvac.config.supply_air_temp_c = perf.supply_temp_c;
            cooling_duct_commit = perf.dynamic_duct;
            cooling_held_off = perf.held_off;
            duct_runtime_fraction = perf.duct_runtime_fraction;

            // The economizer's damper: the step's outdoor-air flow is the
            // damper position's fraction of the design flow at the fan's
            // duty (the IAQ floor at the minimum, the design flow at the
            // free-cooling position), and the damper's share of the fan's
            // energy moves that flow: the damper's fan-power penalty,
            // metered on the same fan-power constant the coil's supply
            // flow uses. The perf's credit is that flow's sensible
            // cooling, already deducted from the DX stage load; the port
            // contribution below nets the same value, so the unit's
            // zone-facing flow and its reported service are one net, two
            // faces.
            if let Some(econ) = &self.economizer {
                let fan_duty = self.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
                oa_flow_at_fan_duty_m3_s =
                    self.damper_position_fraction * econ.damper.design_oa_flow_m3_s * fan_duty;
                fan_w += self.hvac.linear_fan_power_w(oa_flow_at_fan_duty_m3_s);
            }

            // Apply compound load multipliers (duty cycle * transient load * DR).
            effective_load = (self.ctrl_duty_cycle
                * self.ctrl_load_fraction
                * self.dr_load_fraction
                * self.dr_duty_cycle)
                .clamp(0.0, 1.0);

            // Apply PowerLimit: clamp electric, proportionally reduce thermal.
            let total_electric_w = compressor_w + fan_w;
            let (final_electric_w, applied_thermal_ratio) = if self.ctrl_power_limit_w.is_finite()
                && total_electric_w > self.ctrl_power_limit_w
            {
                let ratio = self.ctrl_power_limit_w / total_electric_w.max(f64::MIN_POSITIVE);
                (self.ctrl_power_limit_w, ratio)
            } else {
                (total_electric_w, 1.0)
            };
            thermal_ratio = applied_thermal_ratio;
            // The delivered runtime fraction reflects both the load multipliers
            // and the PowerLimit reduction, so the crankcase heater and the
            // companion interlock read the compressor's actual duty.
            self.last_cooling_rtf = (perf.rtf * effective_load * thermal_ratio).clamp(0.0, 1.0);

            compressor_w = (compressor_w * thermal_ratio * effective_load).max(0.0);
            fan_w = (fan_w * thermal_ratio * effective_load).max(0.0);
            let _ = final_electric_w; // used via thermal_ratio above
            sensible_cooling_w *= thermal_ratio * effective_load;
            latent_cooling_w *= thermal_ratio * effective_load;

            // Fan waste heat partially offsets cooling capacity delivered to
            // the zone (OCHRE HVAC.py line 543: delivered_heat = heat_gain * shr + fan_power).
            // For cooling: heat_gain is negative, fan_power is positive.
            // The step's applied free-cooling credit: the perf's OA term
            // after the same load and power-limit scalings the coil's
            // delivery takes. The port's cooling contribution nets it
            // beside the coil's share; the net's floor at zero (counted in
            // the clamp census) covers the step where the fan's own waste
            // heat exceeds the damper's OA cooling plus the deferred coil,
            // a heat gain the cooling category's sign convention cannot
            // carry, so the excess rides the fan's heat term instead of
            // flipping the category's sign.
            economizer_credit_applied_w = perf.economizer_credit_w * thermal_ratio * effective_load;

            self.hvac.advance_speed_timer(dt.as_secs_f64());
            self.run_time_s += dt.as_secs_f64();
            self.cycle_on_steps += 1;
        } else {
            self.last_cooling_rtf = 0.0;
            self.cycle_off_steps += 1;
            self.hvac.runtime.time_at_current_speed_s = 0.0;
            self.hvac.update_prev_zone_temp(None);
            // Off-step bookkeeping for the startup-ramp edge detector: record
            // `was_on = false` so the next Cooling step is a true off→on
            // transition and fires a fresh ramp reset (the timer itself is
            // preserved across off-steps; see StartupConfig::capacity_multiplier).
            // OCHRE's equivalent state (`mode_prev = self.mode`) is updated
            // unconditionally every timestep in update_results (HVAC.py:616),
            // which is what makes its `"HP" not in self.mode_prev` reset check
            // (HVAC.py:978-979) fire on a genuine restart. Skipping this call
            // on off-steps freezes `was_on` at its last on-step value and a
            // cold restart never re-triggers the ramp. Mirrors
            // ASHPHeater::compute_step, which reaches
            // apply_startup_capacity_degradation unconditionally every timestep.
            // The returned capacity is unused — the compressor is off.
            self.hvac
                .apply_startup_capacity_degradation(0.0, dt_min, false);
        }

        // Crankcase heater: draws power when outdoor temp is below threshold
        // AND the cooling coil is not running.
        // A de-energized bus (grid outage without backup) also removes the
        // crankcase heater's supply — it is a standby load, not a source.
        // A unit declared to serve none of its axis load stays in `Standby`:
        // its crankcase heater draws nothing. The declared load fraction no
        // longer scales the served surface; the sequential allocator sets the
        // control request and the control pass holds a zero fraction in
        // `Standby`.
        let space_fraction_active = self.hvac.config.space_fraction > 0.0;
        let crankcase_w = if env.grid.bus_energized(bus_id) && space_fraction_active {
            self.crankcase_heater_power_internal(env.weather.outdoor_temp_c, self.last_cooling_rtf)
        } else {
            0.0
        };
        if crankcase_w > 0.0 {
            self.crankcase_heater_on = true;
            self.crankcase_heater_w = crankcase_w;
        }

        // The moment's nominal component draw: the components' pre-scaling
        // sum, the composition the scaled sum below evaluates through their
        // own rows (the compressor and fan motors through their recorded
        // rows, the crankcase heater through the impedance share). The
        // premise aggregate weights this unit by it and answers the
        // assembled response, the scaled sum over it. The state whose
        // reference draw this is carries the control composition the step
        // applied: duty cycle and load fraction, and an active power limit
        // (the compressor and fan were scaled by `thermal_ratio` above), so
        // under a limit the base is the capped reference draw, not the
        // nameplate rating: the step's own reference-voltage draw.
        let nominal_component_w = compressor_w + fan_w + self.crankcase_heater_w;
        let mut last_nominal_draw_w = (nominal_component_w > 0.0).then_some(nominal_component_w);
        // Apply the bus-voltage multipliers once: the thermal and humidity
        // port writes, the electrical port, the sub-meters and CoreOutput
        // all read the same voltage-scaled draw.
        let compressor_w = compressor_w * motor_multiplier;
        let fan_w = fan_w * fan_multiplier;
        let mut crankcase_w = self.crankcase_heater_w * resistive_multiplier;

        // Served extensive quantities, computed once at the service
        // boundary: the bus energized fraction scales every extensive
        // surface the unit writes (thermal and humidity ports, electrical
        // port, telemetry, CoreOutput, EBM input, GSHP borehole balance).
        // Intensive quantities (COP, SHR, PLR, setpoints) stay unscaled.
        let mut served_sensible_w = availability.served(sensible_cooling_w);
        let mut served_latent_w = availability.served(latent_cooling_w);
        let mut served_econ_credit_w = availability.served(economizer_credit_applied_w);
        self.economizer_free_cooling_w = served_econ_credit_w;
        // The controls' load fraction and an active power limit both scale
        // the coil's delivered capacity and the fan's average power; the
        // outdoor-air flow the fan passes scales with them too. The
        // published flow is therefore the same flow the credit is metered
        // against, so a consumer reading the flow and the outdoor condition
        // recovers the credit. Guarded so a unit without an economizer keeps
        // its damper-free step.
        if self.economizer.is_some() {
            self.economizer_oa_flow_m3_s =
                availability.served(oa_flow_at_fan_duty_m3_s * effective_load * thermal_ratio);
        }
        // Store post-voltage, post-availability compressor power for
        // `GshpCooler::step` to pair with the served coil cooling.
        self.last_compressor_w = availability.served(compressor_w);
        let mut served_fan_w = availability.served(fan_w);
        let mut served_compressor_w = availability.served(compressor_w);
        let mut served_crankcase_w = availability.served(crankcase_w);
        let mut switchover_unserved_w = availability.unserved(compressor_w + fan_w + crankcase_w);
        let mut electric_w = availability.served(compressor_w + fan_w + crankcase_w);
        // Q from the already-computed (voltage-scaled, served) real power, per
        // component (see `hvac::reactive`): compressor at the unit ZIP
        // (pf 0.96), blower/condenser fans at pf 0.87. The crankcase
        // heater is resistive (pf 1.0) and contributes Q ≡ 0.
        let mut reactive_power_var =
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, served_compressor_w, bus_voltage_pu)
                + self.fan_zip.reactive_var_cached(
                    &self.fan_zip_pf_cache,
                    served_fan_w,
                    bus_voltage_pu,
                );

        // Dynamic ducted cooling evaluates the coupled forward model on the
        // final committed airstream. A step with no sensible cooling or no net
        // total cooling holds the coil and fan off instead of flipping the
        // cooling category's sign.
        let static_fallback_delivery = |served_fraction, duct_loss_fraction| {
            let airstream_sensible_w = -served_sensible_w - served_econ_credit_w + served_fan_w;
            let airstream_latent_w = -served_latent_w;
            let served_net_sensible_w = airstream_sensible_w.min(0.0) * served_fraction;
            let served_net_latent_w = airstream_latent_w * served_fraction;
            DynamicDuctDelivery {
                served_sensible_w: served_net_sensible_w,
                served_latent_w: served_net_latent_w,
                duct_zone_sensible_w: airstream_sensible_w.min(0.0) * duct_loss_fraction,
                duct_zone_latent_w: airstream_latent_w * duct_loss_fraction,
                infiltration_sensible_w: 0.0,
                duct_loss_w: directional_duct_loss_w(
                    -(airstream_sensible_w + airstream_latent_w)
                        + served_net_sensible_w
                        + served_net_latent_w,
                ),
                held_off: false,
            }
        };
        let mut dynamic_delivery: Option<DynamicDuctDelivery> = None;
        if self.operating_mode == OperatingMode::Cooling
            && let Some(commit) = cooling_duct_commit
        {
            match commit {
                DynamicCoolingCommit::HeldOff => {
                    dynamic_delivery = Some(DynamicDuctDelivery {
                        held_off: true,
                        ..DynamicDuctDelivery::default()
                    });
                }
                DynamicCoolingCommit::StaticFallback {
                    served_fraction,
                    duct_loss_fraction,
                } => {
                    dynamic_delivery = Some(static_fallback_delivery(
                        served_fraction,
                        duct_loss_fraction,
                    ));
                }
                DynamicCoolingCommit::Dynamic {
                    flow_m3_s,
                    on_cycle_coil_econ_cooling_w,
                    full_on_fan_heat_w,
                } => {
                    let airstream_sensible_w =
                        -served_sensible_w - served_econ_credit_w + served_fan_w;
                    let airstream_latent_w = -served_latent_w;
                    // Curtailment scales average heat and fan runtime. The
                    // on-cycle state still describes the energized part of
                    // the step, so it must not carry those average scalings.
                    let on_cycle_sensible_w =
                        -on_cycle_coil_econ_cooling_w + full_on_fan_heat_w * fan_multiplier;
                    let plr = self.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
                    let runtime_fraction = (duct_runtime_fraction
                        * effective_load
                        * thermal_ratio
                        * availability.fraction())
                    .clamp(0.0, 1.0);
                    match self.hvac.resolve_dynamic_duct_at_flow(env, flow_m3_s)? {
                        super::duct_distribution::DynamicDuctResolution::StaticFallback {
                            served_fraction,
                            duct_loss_fraction,
                        } => {
                            dynamic_delivery = Some(static_fallback_delivery(
                                served_fraction,
                                duct_loss_fraction,
                            ));
                        }
                        super::duct_distribution::DynamicDuctResolution::Dynamic {
                            stage,
                            conditions,
                            context,
                        } => {
                            let operation = hares_physics::duct_model::DuctOperation {
                                part_load_ratio: plr,
                                runtime_fraction,
                                airstream_sensible_w,
                                airstream_latent_w,
                                on_cycle_sensible_w,
                            };
                            let forward = stage.forward(&conditions, Some(&context), &operation)?;
                            let attempted =
                                airstream_sensible_w != 0.0 || airstream_latent_w != 0.0;
                            if attempted
                                && super::duct_distribution::dynamic_cooling_delivery_holds_off(
                                    forward.served_sensible_w,
                                    forward.served_latent_w,
                                )
                            {
                                dynamic_delivery = Some(DynamicDuctDelivery {
                                    held_off: true,
                                    ..DynamicDuctDelivery::default()
                                });
                            } else {
                                let duct_loss_w = directional_duct_loss_w(
                                    -(airstream_sensible_w + airstream_latent_w)
                                        + forward.served_sensible_w
                                        + forward.served_latent_w,
                                );
                                dynamic_delivery = Some(DynamicDuctDelivery {
                                    served_sensible_w: forward.served_sensible_w,
                                    served_latent_w: forward.served_latent_w,
                                    duct_zone_sensible_w: forward.duct_zone_sensible_w,
                                    duct_zone_latent_w: forward.duct_zone_latent_w,
                                    infiltration_sensible_w: forward.infiltration_sensible_w,
                                    duct_loss_w,
                                    held_off: false,
                                });
                            }
                        }
                    }
                }
            }
        }
        if cooling_held_off || dynamic_delivery.is_some_and(|delivery| delivery.held_off) {
            served_sensible_w = 0.0;
            served_latent_w = 0.0;
            served_econ_credit_w = 0.0;
            self.economizer_free_cooling_w = 0.0;
            served_fan_w = 0.0;
            served_compressor_w = 0.0;
            self.last_compressor_w = 0.0;
            self.last_cooling_rtf = 0.0;
            self.hvac.runtime.duty_cycle = 0.0;
            self.run_time_s = pre_cooling_run_time_s;
            self.cycle_on_steps = pre_cooling_on_steps;
            self.cycle_off_steps += 1;
            self.hvac.runtime.time_at_current_speed_s = 0.0;
            self.hvac.runtime.plf_state = pre_cooling_plf;
            self.hvac.runtime.startup = pre_cooling_startup;
            self.hvac
                .apply_startup_capacity_degradation(0.0, dt_min, false);
            self.hvac.update_prev_zone_temp(None);
            self.damper_position_fraction = self
                .economizer
                .as_ref()
                .map_or(0.0, |econ| econ.minimum_position_fraction);
            self.economizer_oa_flow_m3_s = 0.0;
            // The planned compressor runtime suppressed the crankcase heater
            // before the duct forward pass. Now that the step is genuinely
            // off, recompute its standby draw from the actual zero runtime.
            self.crankcase_heater_w = if env.grid.bus_energized(bus_id) && space_fraction_active {
                self.crankcase_heater_power_internal(env.weather.outdoor_temp_c, 0.0)
            } else {
                0.0
            };
            self.crankcase_heater_on = self.crankcase_heater_w > 0.0;
            crankcase_w = self.crankcase_heater_w * resistive_multiplier;
            served_crankcase_w = availability.served(crankcase_w);
            electric_w = availability.served(crankcase_w);
            switchover_unserved_w = availability.unserved(crankcase_w);
            reactive_power_var = 0.0;
            last_nominal_draw_w =
                (self.crankcase_heater_w > 0.0).then_some(self.crankcase_heater_w);
            self.operating_mode = OperatingMode::Off;
        }

        // The cooling unit's zone-facing sensible flow: the coil's served
        // share nets beside the economizer's free-cooling credit and the
        // fan's waste heat, with the sensible net floored at zero. The floor
        // covers the step where the fan's waste heat exceeds the damper's OA
        // cooling plus the deferred coil, a heat gain the cooling category's
        // sign convention cannot carry, so the excess rides the fan's heat
        // term instead of flipping the category's sign (counted in the clamp
        // census). Latent removal remains a cooling flow. Zero on every
        // non-cooling step.
        let mut served_net_cooling_w = 0.0;
        if self.operating_mode == OperatingMode::Cooling {
            served_net_cooling_w = -served_sensible_w - served_econ_credit_w + served_fan_w;
            if let Some(delivery) = &dynamic_delivery {
                if !delivery.held_off
                    && (delivery.served_sensible_w != 0.0
                        || delivery.served_latent_w != 0.0
                        || delivery.duct_zone_sensible_w != 0.0
                        || delivery.duct_zone_latent_w != 0.0)
                {
                    self.hvac.write_dynamic_duct_contributions(
                        ports,
                        delivery,
                        ThermalCategory::HvacCooling,
                    )?;
                }
            } else {
                if served_net_cooling_w > 0.0 {
                    #[cfg(feature = "observe")]
                    hares_types::clamp_census::record(
                        hares_types::clamp_census::ClampSite::EconomizerNetCoolingFloor,
                    );
                }
                self.hvac.write_zone_thermal_contributions(
                    ports,
                    served_net_cooling_w.min(0.0),
                    -served_latent_w,
                    ThermalCategory::HvacCooling,
                )?;

                if served_latent_w.abs() > 0.0 {
                    let moisture_mass_flow_kg_s =
                        -served_latent_w / LATENT_HEAT_VAPORISATION_0C_J_KG;
                    for &(zone, fraction) in &self.hvac.config.zone_heat_fractions {
                        if fraction > 0.0 {
                            ports.accumulate(&PortContribution::Humidity {
                                zone,
                                moisture_mass_flow_kg_s: moisture_mass_flow_kg_s * fraction,
                                paired_latent_gain_w: -served_latent_w * fraction,
                            })?;
                        }
                    }
                    if let DuctDistributionState::Static {
                        duct_loss_fraction, ..
                    } = &self.hvac.duct_distribution
                        && *duct_loss_fraction > 0.0
                        && let Some(duct_zone) = self.hvac.config.duct_zone_id
                        && Some(duct_zone) != self.hvac.config.zone_id
                    {
                        ports.accumulate(&PortContribution::Humidity {
                            zone: duct_zone,
                            moisture_mass_flow_kg_s: moisture_mass_flow_kg_s * *duct_loss_fraction,
                            paired_latent_gain_w: -served_latent_w * *duct_loss_fraction,
                        })?;
                    }
                }
            }
        }

        if electric_w > 0.0 || reactive_power_var != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: electric_w,
                reactive_power_var,
                bus_id,
                switchover_unserved_w,
            })?;
        }

        // Telemetry reports delivered (post-DSE) values for the conditioned zone.
        let dse = self.hvac.effective_duct_dse();
        // ASHRAE 152: duct_loss = served_capacity * (1 - dse).
        // served_sensible_w + served_latent_w are the served pre-DSE values
        // from the service boundary.
        let static_duct_loss_w = (served_sensible_w + served_latent_w) * (1.0 - dse);
        let duct_loss_w =
            dynamic_delivery.map_or(static_duct_loss_w, |delivery| delivery.duct_loss_w);
        let duct_infiltration_w =
            dynamic_delivery.map_or(0.0, |delivery| delivery.infiltration_sensible_w);
        let (telemetry_sensible_cooling_w, telemetry_latent_cooling_w) = match &dynamic_delivery {
            Some(delivery) if !delivery.held_off => (
                (-delivery.served_sensible_w).max(0.0),
                (-delivery.served_latent_w).max(0.0),
            ),
            Some(_) => (0.0, 0.0),
            None => (served_sensible_w * dse, served_latent_w * dse),
        };
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            electric_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.sensible_cooling_w,
            tk::SENSIBLE_COOLING_W,
            telemetry_sensible_cooling_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_cooling_w,
            tk::LATENT_COOLING_W,
            telemetry_latent_cooling_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.coil_sensible_cooling_w,
            tk::COIL_SENSIBLE_COOLING_W,
            served_sensible_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.coil_latent_cooling_w,
            tk::COIL_LATENT_COOLING_W,
            served_latent_w,
        );
        // OCHRE HVAC.py:595 reports Latent Gains as the served pre-DSE latent.
        // served_latent_w is that value, so it is written without a second
        // scaling.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_gains_w,
            tk::LATENT_GAINS_W,
            served_latent_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fan_heat_w,
            tk::FAN_HEAT_W,
            served_fan_w,
        );
        // OCHRE HVAC.py:575: main_power = total_input_w - fan_w.
        // For cooling equipment total_input = compressor + fan, so main = compressor.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.main_power_kw,
            tk::MAIN_POWER_KW,
            served_compressor_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.duct_loss_w,
            tk::DUCT_LOSS_W,
            duct_loss_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.duct_infiltration_w,
            tk::DUCT_INFILTRATION_W,
            duct_infiltration_w,
        );
        // SHR registers at the first cooling step (the contract's
        // null-until-first-cooling timeline, the record path pairing the
        // value with the step's delivered sensible cooling). The cached
        // write's `set_or_register` fallback preserves that registration;
        // later steps update the dense slot without hashing the key.
        if served_sensible_w > 0.0 {
            #[cfg(test)]
            let site_before = hares_types::alloc_count::thread_allocations();
            self.telemetry.set_cached(
                &mut self.telemetry_caches.shr,
                tk::SHR,
                self.hvac.config.shr,
            );
            #[cfg(test)]
            if let (Some(before), Some(after)) =
                (site_before, hares_types::alloc_count::thread_allocations())
            {
                COOLING_SHR_TELEMETRY_SITE
                    .with(|site| site.set(site.get().saturating_add(after.saturating_sub(before))));
            }
        }
        let original_mode = self.operating_mode;
        let (post_dse_sensible_w, post_dse_latent_w, delivered_thermal_w) =
            if let Some(delivery) = &dynamic_delivery {
                if delivery.held_off {
                    (0.0, 0.0, 0.0)
                } else {
                    let sensible_w = delivery.served_sensible_w;
                    let latent_w = delivery.served_latent_w;
                    (-sensible_w, -latent_w, sensible_w + latent_w)
                }
            } else {
                let post_sensible = served_sensible_w * dse;
                let post_latent = served_latent_w * dse;
                let thermal = if served_net_cooling_w > 0.0 {
                    -post_latent
                } else {
                    (-(post_sensible + post_latent) - self.economizer_free_cooling_w * dse
                        + served_fan_w * dse)
                        .min(0.0)
                };
                (post_sensible, post_latent, thermal)
            };
        // The delivered thermal flow counts as activity, the same term the
        // mode-flow guard's active-mode rule and the ASHP heater's mode
        // resolution count: a unit whose space fraction serves none of the
        // load (fraction_load_served = 0, a heating-only heat pump's cooling
        // side) delivers no thermal flow and no electrical draw, so it
        // resolves to Standby rather than reporting an active mode backed by
        // nothing.
        let has_nonzero_flow = electric_w > 0.0 || delivered_thermal_w != 0.0;
        self.operating_mode =
            original_mode.resolve_idle(has_nonzero_flow, Some(delivered_thermal_w));
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.operating_mode.as_code(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cooling_oat_lockout,
            tk::COOLING_OAT_LOCKOUT,
            if self.cooling_oat_locked_out {
                1.0
            } else {
                0.0
            },
        );
        // The economizer's damper surface: the published fraction, the OA
        // flow the fan passed and the free-cooling credit by which the DX
        // stage load was reduced. The keys exist only when the unit
        // declares an economizer (the init's registration), so an
        // unconfigured unit writes nothing here.
        if self.economizer.is_some() {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.economizer_oa_damper_position,
                tk::ECONOMIZER_OA_DAMPER_POSITION,
                self.damper_position_fraction,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.economizer_oa_flow_m3_s,
                tk::ECONOMIZER_OA_FLOW_M3_S,
                self.economizer_oa_flow_m3_s,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.economizer_free_cooling_w,
                tk::ECONOMIZER_FREE_COOLING_W,
                self.economizer_free_cooling_w,
            );
        }
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.speed_index,
            tk::SPEED_INDEX,
            self.hvac.runtime.last_speed_index as f64,
        );
        // COP per AHRI/SEER convention: excludes fan power from denominator.
        // The COP of a step with no compressor input is undefined, not zero:
        // None (the cell null) when the compressor did not run.
        let compressor_only_w = served_compressor_w;
        let total_cooling_w = served_sensible_w + served_latent_w;
        let cop = if compressor_only_w > 1e-6 {
            Some(
                (total_cooling_w / compressor_only_w)
                    // AHRI 210/240-2023: AC cooling COP ~2.3–4.1 W/W; clamp to [0.0, 8.0]
                    // to exclude physically impossible values from telemetry. Non-finite
                    // input survives the clamp: a NaN COP reaching telemetry is a typed
                    // error in every build.
                    .clamp(0.0, 8.0),
            )
        } else {
            None
        };
        if cop.is_some_and(|cop| !cop.is_finite()) {
            return Err(HaresError::InvariantViolation {
                check_name: "ac_cooling_cop_finite".to_string(),
                value: cop.unwrap_or(f64::NAN),
                tolerance: 0.0,
            });
        }
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cop,
            tk::COP,
            cop.unwrap_or(0.0),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_fraction,
            tk::RUNTIME_FRACTION,
            self.last_cooling_rtf.clamp(0.0, 1.0),
        );
        // Sub-metering telemetry matches ELECTRIC_KW and MAIN_POWER_KW, so
        // per-component telemetry sums to the unit total.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.compressor_kw,
            tk::COMPRESSOR_KW,
            served_compressor_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fan_kw,
            tk::FAN_KW,
            served_fan_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.crankcase_kw,
            tk::CRANKCASE_KW,
            served_crankcase_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.supply_temp_c,
            tk::SUPPLY_TEMP_C,
            self.hvac.config.supply_air_temp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.apparatus_dew_point_c,
            tk::APPARATUS_DEW_POINT_C,
            self.last_adp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.bypass_factor,
            tk::BYPASS_FACTOR,
            self.last_bypass_factor,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.max_capacity_fraction,
            tk::MAX_CAPACITY_FRACTION,
            self.hvac.control.max_capacity_fraction,
        );
        let sp = self.hvac.effective_setpoints();
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heating_setpoint_c,
            tk::HEATING_SETPOINT_C,
            sp.heating_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cooling_setpoint_c,
            tk::COOLING_SETPOINT_C,
            sp.cooling_c,
        );
        let schedule_stage = self
            .hvac
            .thermostat_fsm
            .static_setpoints
            .with_schedule_override(self.hvac.thermostat_fsm.schedule_setpoints);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.schedule_heating_setpoint_c,
            tk::SCHEDULE_HEATING_SETPOINT_C,
            schedule_stage.heating_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.schedule_cooling_setpoint_c,
            tk::SCHEDULE_COOLING_SETPOINT_C,
            schedule_stage.cooling_c,
        );
        if let Some(ref rt) = self.hvac.thermostat_fsm.runtime_setpoints {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.runtime_heating_setpoint_c,
                tk::RUNTIME_HEATING_SETPOINT_C,
                rt.heating_c.unwrap_or(0.0),
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.runtime_cooling_setpoint_c,
                tk::RUNTIME_COOLING_SETPOINT_C,
                rt.cooling_c.unwrap_or(0.0),
            );
        }
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.speed_frac,
            tk::SPEED_FRAC,
            self.hvac.runtime.last_speed_frac,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.part_load_ratio,
            tk::PART_LOAD_RATIO,
            self.hvac.runtime.duty_cycle,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.part_load_factor,
            tk::PART_LOAD_FACTOR,
            self.hvac.runtime.plf_state,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.startup_multiplier,
            tk::STARTUP_MULTIPLIER,
            self.hvac.runtime.startup.current_multiplier(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.time_since_start_min,
            tk::TIME_SINCE_START_MIN,
            self.hvac.runtime.startup.time_since_start_min,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.duty_cycle,
            tk::DUTY_CYCLE,
            self.hvac.runtime.duty_cycle,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.time_at_current_speed_s,
            tk::TIME_AT_CURRENT_SPEED_S,
            self.hvac.runtime.time_at_current_speed_s,
        );
        let mode_duration_s = (env.current_time
            - self
                .hvac
                .thermostat_fsm
                .mode_start_at
                .unwrap_or(env.current_time))
        .num_milliseconds()
        .max(0) as f64
            / 1000.0;
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.mode_duration_s,
            tk::MODE_DURATION_S,
            mode_duration_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.min_on_time_s,
            tk::MIN_ON_TIME_S,
            self.hvac.thermostat_fsm.min_on_time_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.min_off_time_s,
            tk::MIN_OFF_TIME_S,
            self.hvac.thermostat_fsm.min_off_time_s,
        );
        write_ebm_telemetry(
            ebm_window,
            post_dse_sensible_w + post_dse_latent_w,
            &mut self.telemetry,
            &mut self.telemetry_caches.helpers,
        )?;
        // The base commits only after the step's fallible work: a failed
        // step leaves the checkpointed state unchanged.
        self.last_nominal_draw_w = last_nominal_draw_w;
        let active_setpoint_c = match original_mode {
            OperatingMode::Cooling => sp.cooling_c,
            OperatingMode::Heating => sp.heating_c,
            _ => sp.cooling_c,
        };
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_w.max(0.0))),
                reactive_power_var: Some(reactive_power_var),
                fuel_w: None,
                thermal_output_w: Some(delivered_thermal_w),
                sensible_cooling_w: Some(-post_dse_sensible_w),
                latent_cooling_w: Some(if post_dse_latent_w < 0.0 {
                    0.0
                } else {
                    -post_dse_latent_w
                }),
            },
            state: CoreState {
                operating_mode: Some(self.operating_mode),
                soc: None,
                speed_index: Some(self.hvac.runtime.last_speed_index as u8),
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance {
                cop,
                main_power_w: Some(served_compressor_w),
            },
        };

        // Advance the DR duration once per successful step, at the step's end. The
        // thermal pipeline calls a control pass before the solver-feedback
        // phase and again after the control dispatch, so a countdown in the
        // committing pass would land the post-event release after the solve,
        // which read the still-forced-off mode and solved nothing; the
        // release step then ran the unit's raw full duty, unmetered.
        // Advancing here puts the release on the next step's first control
        // pass, ahead of the solve, so the release step delivers the solved
        // capacity; the step whose interval the event covers keeps the
        // event's own dispatch level (the partial sheds included), and the
        // timer reverts after it.
        if let Some(remaining) = self.dr_duration_remaining_s.as_mut() {
            *remaining -= dt.as_secs_f64();
            if *remaining <= 0.0 {
                self.dr_duration_remaining_s = None;
                self.dr_level = DRLevel::Normal;
                self.dr_setpoint_offset_c = 0.0;
                self.dr_load_fraction = 1.0;
                self.dr_duty_cycle = 1.0;
            }
        }

        #[cfg(feature = "observe")]
        {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.startup_timer_reset_count,
                tk::STARTUP_TIMER_RESET_COUNT,
                self.hvac.runtime.startup.reset_count as f64,
            );
        }

        Ok(())
    }

    /// Internal crankcase heater power computation.
    ///
    /// Returns 0 when OAT >= threshold. When below the threshold, power scales
    /// with the fraction of time the cooling coil is not running:
    /// `rated * (1 - cooling_rtf)`.
    fn crankcase_heater_power_internal(&self, outdoor_temp_c: f64, cooling_rtf: f64) -> f64 {
        crankcase_power_w(
            self.crankcase_rated_w,
            self.crankcase_threshold_c,
            self.crankcase_capacity_curve,
            outdoor_temp_c,
            0.0,
            cooling_rtf,
        )
    }

    /// Nominal airflow at the selected stage or adjacent-stage bracket,
    /// read from the configured stage capacity ladder and specific airflow.
    fn selected_stage_flow_m3_s(&self, speed_index: usize, eval_speed_frac: f64) -> f64 {
        let capacities = &self.hvac.config.cooling_capacities_w;
        let low = speed_index.min(capacities.len().saturating_sub(1));
        let high = (low + 1).min(capacities.len().saturating_sub(1));
        let low_flow = self
            .hvac
            .airflow_m3_s_for_capacity_w(capacities.get(low).copied().unwrap_or(0.0));
        let high_flow = self
            .hvac
            .airflow_m3_s_for_capacity_w(capacities.get(high).copied().unwrap_or(0.0));
        (1.0 - eval_speed_frac) * low_flow + eval_speed_frac * high_flow
    }

    /// The entering air's flow and dry-bulb for one stage: the airflow the
    /// stage's capacity implies and the zone air warmed by the fan's shaft
    /// work. Dry-bulb only; the wet-bulb selection is separate so a dry-bulb
    /// that is bit-identical to one already solved can reuse that wet-bulb
    /// without a second iterative psychrometric solve.
    fn coil_entering_flow_and_db(
        &self,
        stage_capacity_w: f64,
        zone: &hares_types::ZoneState,
        env: &EnvironmentState,
    ) -> (f64, f64) {
        let flow_m3_s_for_fan = stage_capacity_w.max(0.0) * self.hvac.config.airflow_m3_s_per_w;
        let fan_power_w = if flow_m3_s_for_fan > 0.0 {
            self.hvac.fan_power_w(flow_m3_s_for_fan)
        } else {
            0.0
        };
        self.coil_entering_flow_and_db_with_fan_power(stage_capacity_w, fan_power_w, zone, env)
    }

    /// Entering air's flow and dry-bulb for one stage using an explicit fan
    /// shaft power, so a caller that meters a blended fan draw heats the coil
    /// with that same power.
    fn coil_entering_flow_and_db_with_fan_power(
        &self,
        stage_capacity_w: f64,
        fan_power_w: f64,
        zone: &hares_types::ZoneState,
        env: &EnvironmentState,
    ) -> (f64, f64) {
        let flow_m3_s_for_fan = stage_capacity_w.max(0.0) * self.hvac.config.airflow_m3_s_per_w;
        let fan_shaft_heat_correction_c = if flow_m3_s_for_fan > 0.0 {
            use hares_physics::{
                air_properties::moist_air_density_kg_m3,
                psychrometrics::SPECIFIC_HEAT_DRY_AIR_KJ_KG_K,
            };
            let rho = moist_air_density_kg_m3(
                env.weather.pressure_kpa * 1000.0,
                zone.temperature_c,
                zone.humidity_ratio.max(0.0),
            );
            let mfr = flow_m3_s_for_fan * rho;
            if mfr > 0.0 {
                // The delta-K the fan's shaft heat adds to the entering
                // air: W over (kg/s x J/(kg.K)); the specific heat in
                // kJ carries its 1000 here.
                fan_power_w / (mfr * SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * 1000.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let coil_entering_db_c = zone.temperature_c + fan_shaft_heat_correction_c;
        (flow_m3_s_for_fan, coil_entering_db_c)
    }

    /// The entering wet-bulb for one dry-bulb. With a bit-identical entering
    /// dry-bulb the solve is the same call `zone_wb_c` already made: the coil
    /// path's pre-clamp (`humidity_ratio.max(0.0)`) is absorbed by the
    /// solver's own `max(MIN_HUMIDITY_RATIO)` for every finite input,
    /// including negatives and signed zero (a non-finite zone wet-bulb fails
    /// the guard in `calculate_performance`), and both paths convert the
    /// pressure as `pressure_kpa * 1000.0`. So the guarded zone wet-bulb
    /// stands in for the iterative solve exactly, bit for bit; any other
    /// dry-bulb re-solves.
    fn coil_entering_wb(
        coil_entering_db_c: f64,
        zone_wb_c: f64,
        zone: &hares_types::ZoneState,
        env: &EnvironmentState,
    ) -> f64 {
        if coil_entering_db_c.to_bits() == zone.temperature_c.to_bits() {
            zone_wb_c
        } else {
            hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
                coil_entering_db_c,
                zone.humidity_ratio.max(0.0),
                env.weather.pressure_kpa * 1000.0,
            )
        }
    }

    /// Evaluate every populated cooling stage's full-on coil state once on
    /// stack arrays: the curve-corrected capacity, full-on SHR, cubic blower
    /// power, and the coil diagnostics the ideal inversion and the committing
    /// step share.
    fn evaluate_ideal_cooling_stages(
        &self,
        env: &EnvironmentState,
        zone: &hares_types::ZoneState,
        zone_wb_c: f64,
        num_speeds: usize,
        source_temp_c: f64,
    ) -> crate::Result<IdealStageEvaluation> {
        let count = num_speeds.min(MAX_SPEEDS);
        #[cfg(test)]
        IDEAL_STAGE_EVALUATION_COUNT.with(|counter| counter.set(counter.get().saturating_add(1)));
        let mut stages = [IdealCoolingStage::default(); MAX_SPEEDS];
        let mut flow_m3_s_by_stage = [0.0_f64; MAX_SPEEDS];
        let mut coils: [Option<CoilResult>; MAX_SPEEDS] = [None; MAX_SPEEDS];
        for stage_index in 0..count {
            let nominal_capacity_w = self
                .hvac
                .config
                .cooling_capacities_w
                .get(stage_index)
                .copied()
                .unwrap_or(0.0)
                .max(0.0);
            let flow_m3_s = self.hvac.airflow_m3_s_for_capacity_w(nominal_capacity_w);
            flow_m3_s_by_stage[stage_index] = flow_m3_s;
            let blower_fan_w = if flow_m3_s > 0.0 {
                self.hvac.fan_power_w(flow_m3_s)
            } else {
                0.0
            };
            let (_, entering_db_c) = self.coil_entering_flow_and_db_with_fan_power(
                nominal_capacity_w,
                blower_fan_w,
                zone,
                env,
            );
            let entering_wb_c = Self::coil_entering_wb(entering_db_c, zone_wb_c, zone, env);
            let cap_eval = self.hvac.interpolated_biquadratic(
                stage_index * 2,
                0.0,
                num_speeds,
                entering_wb_c,
                source_temp_c,
                self.flow_fraction_correction,
            );
            let corrected_capacity_w = (nominal_capacity_w * cap_eval.flow_adjusted).max(0.0);
            let coil = calculate_shr(
                entering_db_c,
                zone.humidity_ratio,
                env.weather.pressure_kpa,
                corrected_capacity_w,
                flow_m3_s,
                self.ao_for_speed(stage_index),
            )?;
            stages[stage_index] = IdealCoolingStage {
                capacity_w: corrected_capacity_w,
                shr: coil.shr.clamp(0.0, 1.0),
                blower_fan_w,
            };
            coils[stage_index] = Some(coil);
        }
        let max_capacity_w = stages[..count]
            .iter()
            .map(|stage| stage.capacity_w)
            .fold(0.0_f64, f64::max);
        Ok(IdealStageEvaluation {
            stages,
            flow_m3_s: flow_m3_s_by_stage,
            coils,
            count,
            max_capacity_w,
        })
    }

    /// Return the condition-cached zone wet-bulb temperature and full-on ideal
    /// stage ladder, evaluating on stack arrays only when any psychrometric or
    /// curve-input bit pattern differs from the previous evaluation.
    fn cached_ideal_cooling_stages(
        &self,
        env: &EnvironmentState,
        zone_id: hares_types::ZoneId,
        zone: &hares_types::ZoneState,
        num_speeds: usize,
        source_temp_c: f64,
    ) -> crate::Result<(f64, IdealStageEvaluation)> {
        let key = IdealStageCacheKey {
            zone_temp_bits: zone.temperature_c.to_bits(),
            zone_humidity_bits: zone.humidity_ratio.to_bits(),
            pressure_kpa_bits: env.weather.pressure_kpa.to_bits(),
            source_temp_bits: source_temp_c.to_bits(),
            num_speeds,
            flow_fraction_correction_bits: self.flow_fraction_correction.to_bits(),
        };
        {
            let guard = self
                .ideal_stage_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cached) = *guard
                && cached.key == key
            {
                return Ok((cached.zone_wb_c, cached.eval));
            }
        }
        let zone_wb_c =
            hares_physics::psychrometrics::zone_wet_bulb_c(zone, env.weather.pressure_pa());
        if !zone_wb_c.is_finite() {
            return Err(HaresError::Equipment(format!(
                "zone {zone_id:?} wet_bulb_c must be finite before HVAC cooling step"
            )));
        }
        let eval =
            self.evaluate_ideal_cooling_stages(env, zone, zone_wb_c, num_speeds, source_temp_c)?;
        {
            let mut guard = self
                .ideal_stage_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(CachedIdealStageEvaluation {
                key,
                zone_wb_c,
                eval,
            });
        }
        Ok((zone_wb_c, eval))
    }

    /// Evaluate the ideal stage ladder (reusing the condition-keyed cache
    /// across previews and commit), full-on economizer terms, and exact
    /// net-sensible inverse at the committing startup state. Returns the zone
    /// wet-bulb temperature, stage evaluation, and solver outcome so committing
    /// resolution can reuse both the wet-bulb and stage coils.
    fn evaluate_ideal_cooling_outcome(
        &self,
        conditions: IdealCoolingConditions<'_>,
        dt_min: f64,
        preview: IdealCoolingPreview,
    ) -> crate::Result<(
        f64,
        IdealStageEvaluation,
        IdealCoolingOutcome,
        Option<StaticDuctFallback>,
    )> {
        let (zone_wb_c, eval) = self.cached_ideal_cooling_stages(
            conditions.env,
            conditions.zone_id,
            conditions.zone,
            conditions.num_speeds,
            conditions.source_temp_c,
        )?;
        let (economizer_credit_w, oa_fan_power_w) = self.ideal_full_on_economizer_terms(
            conditions.zone,
            conditions.env,
            conditions.damper_position_fraction,
        );
        let startup_multiplier = self.preview_startup_multiplier(dt_min);
        let mode = self.ideal_cooling_mode(conditions.num_speeds);
        let request_w = match preview {
            IdealCoolingPreview::Reachability => 0.0,
            IdealCoolingPreview::Request { pre_dse_w } => pre_dse_w,
        };
        let (outcome, fallback) = match evaluate_dynamic_ideal_cooling(
            self,
            conditions.env,
            dynamic_cooling::DynamicCoolingInputs {
                eval: &eval,
                mode,
                request_w,
                startup_multiplier,
                economizer_credit_w,
                oa_fan_power_w,
                max_capacity_fraction: self.hvac.control.max_capacity_fraction,
            },
        )? {
            Some(evaluation) => (evaluation.outcome, evaluation.fallback),
            None => (
                solve_ideal_cooling(&IdealCoolingInputs {
                    stages: &eval.stages[..eval.count],
                    mode,
                    request_w,
                    startup_multiplier,
                    economizer_credit_w,
                    oa_fan_power_w,
                    max_capacity_fraction: self.hvac.control.max_capacity_fraction,
                }),
                None,
            ),
        };
        Ok((zone_wb_c, eval, outcome, fallback))
    }

    fn ideal_cooling_mode(&self, num_speeds: usize) -> IdealCoolingMode {
        let speed_control_mode = self.hvac.config.speed_control_mode;
        if speed_control_mode == SpeedControlMode::VariableSpeedIdeal {
            IdealCoolingMode::VariableSpeed
        } else if speed_control_mode.is_discrete_multi_stage() && num_speeds > 1 {
            IdealCoolingMode::Discrete
        } else {
            IdealCoolingMode::SingleSpeed
        }
    }

    /// Find a dynamic-duct operating point that delivers both sensible and net
    /// total cooling, for reachability when the maximum-sensible point is
    /// latent-dominated.
    fn resolve_dynamic_net_cooling_solution(
        &self,
        env: &EnvironmentState,
        dt_min: f64,
        damper_position_fraction: f64,
    ) -> crate::Result<Option<IdealCoolingSolution>> {
        let zone_id = self.hvac.config.served_zone()?;
        let zone = lookup_zone(env, zone_id)?;
        let num_speeds = self.hvac.config.cooling_capacities_w.len().max(1);
        let source_temp_c = self.source_temp.compute(env);
        let (_zone_wb_c, eval) =
            self.cached_ideal_cooling_stages(env, zone_id, zone, num_speeds, source_temp_c)?;
        let (economizer_credit_w, oa_fan_power_w) =
            self.ideal_full_on_economizer_terms(zone, env, damper_position_fraction);
        let startup_multiplier = self.preview_startup_multiplier(dt_min);
        let mode = self.ideal_cooling_mode(num_speeds);
        find_dynamic_net_cooling_solution(
            self,
            env,
            DynamicReachabilityInputs {
                eval: &eval,
                mode,
                startup_multiplier,
                economizer_credit_w,
                oa_fan_power_w,
                max_capacity_fraction: self.hvac.control.max_capacity_fraction,
            },
        )
    }

    /// Evaluate one ideal cooling preview without mutating runtime state. An
    /// unreadable served zone or coil failure fails closed as `None`.
    fn evaluate_ideal_cooling_preview(
        &self,
        env: &EnvironmentState,
        preview: IdealCoolingPreview,
    ) -> Option<IdealCoolingOutcome> {
        let zone_id = self.hvac.config.served_zone().ok()?;
        let zone = lookup_zone(env, zone_id).ok()?;
        let num_speeds = self.hvac.config.cooling_capacities_w.len().max(1);
        let source_temp_c = self.source_temp.compute(env);
        let damper_position_fraction = self.ideal_preview_damper_position(env);
        let dt_min = env.time_step_secs() / 60.0;
        self.evaluate_ideal_cooling_outcome(
            IdealCoolingConditions {
                env,
                zone_id,
                zone,
                num_speeds,
                source_temp_c,
                damper_position_fraction,
            },
            dt_min,
            preview,
        )
        .ok()
        .map(|(_, _, outcome, _)| outcome)
    }

    fn ideal_preview_damper_position(&self, env: &EnvironmentState) -> f64 {
        let cooling_call = if self.preview_thermostat_mode.is_some() {
            self.preview_thermostat_mode == Some(ThermostatMode::Cooling)
        } else if self.step_cooling_call {
            true
        } else {
            self.operating_mode == OperatingMode::Cooling
        };
        self.economizer_damper_position(env, cooling_call)
    }

    /// Whether the ideal coil can reach positive net-sensible delivery at the
    /// current conditions without a solved request.
    fn ideal_cooling_reachable(&self, env: &EnvironmentState) -> bool {
        if self.hvac.dynamic_ducts_active() {
            let dt_min = env.time_step_secs() / 60.0;
            let damper_position_fraction = self.ideal_preview_damper_position(env);
            if self
                .resolve_coil_capacity_point_for_request(
                    env,
                    dt_min,
                    dynamic_cooling::REACHABILITY_REQUEST_W,
                    true,
                    damper_position_fraction,
                    None,
                )
                .ok()
                .is_some_and(|point| {
                    (point.steady_capacity_w > 0.0 || point.ideal_max_capacity_w > 0.0)
                        && self.dynamic_coil_point_delivers(env, &point, dt_min)
                })
            {
                return true;
            }
            let Ok(Some(candidate)) =
                self.resolve_dynamic_net_cooling_solution(env, dt_min, damper_position_fraction)
            else {
                return false;
            };
            return self
                .resolve_coil_capacity_point_for_request(
                    env,
                    dt_min,
                    -candidate.net_sensible_w,
                    true,
                    damper_position_fraction,
                    Some(candidate),
                )
                .ok()
                .is_some_and(|point| {
                    (point.steady_capacity_w > 0.0 || point.ideal_max_capacity_w > 0.0)
                        && self.dynamic_coil_point_delivers(env, &point, dt_min)
                });
        }
        self.evaluate_ideal_cooling_preview(env, IdealCoolingPreview::Reachability)
            .is_some_and(|outcome| outcome.max_net_sensible_w > 0.0)
    }

    fn ideal_cooling_request_delivers(
        &self,
        env: &EnvironmentState,
        solved_capacity_w: f64,
    ) -> bool {
        let pre_dse_net_sensible_w = self.hvac.pre_dse_capacity_w(solved_capacity_w);
        if pre_dse_net_sensible_w >= -f64::EPSILON {
            return false;
        }
        if self.hvac.dynamic_ducts_active() {
            let dt_min = env.time_step_secs() / 60.0;
            return self
                .resolve_coil_capacity_point_for_request(
                    env,
                    dt_min,
                    solved_capacity_w,
                    true,
                    self.ideal_preview_damper_position(env),
                    None,
                )
                .ok()
                .is_some_and(|point| {
                    (point.steady_capacity_w > 0.0 || point.ideal_max_capacity_w > 0.0)
                        && self.dynamic_coil_point_delivers(env, &point, dt_min)
                });
        }
        self.evaluate_ideal_cooling_preview(
            env,
            IdealCoolingPreview::Request {
                pre_dse_w: -pre_dse_net_sensible_w,
            },
        )
        .and_then(|outcome| outcome.solution)
        .is_some_and(|solution| solution.net_sensible_w > 0.0)
    }

    /// The damper position for a cooling call under the current outdoor
    /// conditions. Preview and committing control share this pure decision so
    /// an opening or closing changeover cannot leave delivery evaluation on
    /// the previous step's position.
    fn economizer_damper_position(&self, env: &EnvironmentState, cooling_call: bool) -> f64 {
        let Some(econ) = &self.economizer else {
            return 0.0;
        };
        let outdoor_temp_c = env.weather.outdoor_temp_c;
        let outdoor_dew_point_c = hares_physics::psychrometrics::dew_point(
            env.weather.outdoor_humidity_ratio,
            env.weather.pressure_pa(),
        );
        let lockout = econ.damper.locked_out(outdoor_temp_c, outdoor_dew_point_c);
        if cooling_call && !lockout && outdoor_temp_c < econ.changeover_setpoint_c {
            1.0
        } else {
            econ.minimum_position_fraction
        }
    }

    /// The full-on economizer free-cooling credit and outdoor-air fan power at
    /// the evaluated damper position, before the part-load ratio scales both.
    fn ideal_full_on_economizer_terms(
        &self,
        zone: &hares_types::ZoneState,
        env: &EnvironmentState,
        damper_position_fraction: f64,
    ) -> (f64, f64) {
        match &self.economizer {
            Some(econ) => {
                let oa_flow_m3_s = damper_position_fraction * econ.damper.design_oa_flow_m3_s;
                let credit_w = if oa_flow_m3_s > 0.0 {
                    let rho = hares_physics::air_properties::moist_air_density_kg_m3(
                        env.weather.pressure_pa(),
                        env.weather.outdoor_temp_c,
                        env.weather.outdoor_humidity_ratio,
                    );
                    (rho * oa_flow_m3_s
                        * hares_physics::constants::CP_DRY_AIR_J_KG_K
                        * (zone.temperature_c - env.weather.outdoor_temp_c))
                        .max(0.0)
                } else {
                    0.0
                };
                let oa_fan_w = self.hvac.linear_fan_power_w(oa_flow_m3_s);
                (credit_w, oa_fan_w)
            }
            None => (0.0, 0.0),
        }
    }

    /// Preview the active-step startup capacity multiplier without mutating the
    /// runtime startup timer; the real timer advances exactly once inside
    /// `calculate_performance`.
    fn preview_startup_multiplier(&self, dt_min: f64) -> f64 {
        if !self.hvac.config.equipment_type.is_heat_pump() {
            return 1.0;
        }
        let mut startup = self.hvac.runtime.startup;
        startup.capacity_multiplier(true, dt_min)
    }

    /// Blend the two stage coil diagnostics for a bracket weight and
    /// discrete-stage blend, matching the precomputed and fallback paths.
    fn blended_bracket_coil(
        coil_lo: &CoilResult,
        coil_hi: Option<&CoilResult>,
        speed_frac: f64,
        discrete_stage_blend: Option<&DiscreteStageBlend>,
    ) -> CoilResult {
        match coil_hi {
            Some(coil_hi) => {
                let f = speed_frac;
                let shr = match discrete_stage_blend {
                    Some(blend) => blend_discrete_stage_capacity_weighted(
                        blend.low_corrected_capacity_w,
                        coil_lo.shr,
                        blend.high_corrected_capacity_w,
                        coil_hi.shr,
                        f,
                    ),
                    None => (1.0 - f) * coil_lo.shr + f * coil_hi.shr,
                };
                CoilResult {
                    shr,
                    supply_temp_c: (1.0 - f) * coil_lo.supply_temp_c + f * coil_hi.supply_temp_c,
                    adp_temp_c: (1.0 - f) * coil_lo.adp_temp_c + f * coil_hi.adp_temp_c,
                    bypass_factor: (1.0 - f) * coil_lo.bypass_factor + f * coil_hi.bypass_factor,
                }
            }
            None => *coil_lo,
        }
    }

    /// Resolve the coil's operating point at the current conditions. Pure:
    /// reads `&self` and the environment and mutates nothing (the runtime
    /// writes the committing pass needs are returned for it to apply). The
    /// committing `calculate_performance` and the non-ideal delivery predicate
    /// share this resolution, so a curve that clamps the selected cooling
    /// bracket to zero suppresses both together instead of only the step.
    /// Static ideal previews use `evaluate_ideal_cooling_preview` with their
    /// explicit reachability or solved-request input; dynamic previews resolve
    /// the same point and final forward composition as the committing step.
    fn resolve_coil_capacity_point(
        &self,
        env: &EnvironmentState,
        dt_min: f64,
    ) -> crate::Result<CoilCapacityPoint> {
        self.resolve_coil_capacity_point_for_request(
            env,
            dt_min,
            self.ideal_capacity_w,
            self.ideal_capacity_signal_arrived,
            self.damper_position_fraction,
            None,
        )
    }

    fn resolve_coil_capacity_point_for_request(
        &self,
        env: &EnvironmentState,
        dt_min: f64,
        ideal_capacity_w: f64,
        ideal_capacity_signal_arrived: bool,
        damper_position_fraction: f64,
        forced_ideal_solution: Option<IdealCoolingSolution>,
    ) -> crate::Result<CoilCapacityPoint> {
        let zone_id = self.hvac.config.served_zone()?;
        let zone = lookup_zone(env, zone_id)?;

        let speed_control_mode = self.hvac.config.speed_control_mode;
        let is_variable_speed = speed_control_mode == SpeedControlMode::VariableSpeedIdeal;
        let is_discrete_speed_mode = speed_control_mode.is_discrete_multi_stage();
        // The ideal request is a post-DSE served-zone net-sensible demand:
        // invert it to the pre-DSE net-sensible demand before economizer
        // credit and fan heat. A non-positive DSE inverts to zero, so every
        // branch below holds the coil off together.
        let pre_dse_ideal_net_sensible_w = self.hvac.pre_dse_capacity_w(ideal_capacity_w);
        // The ideal paths (solver request present) invert the request and
        // deliver it through the selected bracket; the inversion and the
        // delivery below must key off the same condition. Only a raw
        // cooling-sign request that also inverts to a cooling-sign pre-DSE
        // demand runs the ideal solver: wrong-sign and sub-epsilon requests,
        // and a request that fails closed to zero, hold the coil off.
        let ideal_request_active = self.use_ideal
            && ideal_capacity_w < -f64::EPSILON
            && pre_dse_ideal_net_sensible_w < -f64::EPSILON;
        let is_ideal_variable_speed = is_variable_speed && ideal_request_active;
        let (mut speed_index, mut speed_frac) =
            if is_variable_speed || self.use_ideal || self.preview_thermostat_mode.is_none() {
                (
                    self.hvac.runtime.last_speed_index,
                    self.hvac.runtime.last_speed_frac,
                )
            } else {
                // A fine-step preview precedes the committing stage selection.
                // Predict the full-duty fallback selection from the same zone
                // trend rather than reading the previous step's bracket.
                // Committed reads and direct performance calls keep the
                // runtime's explicit bracket.
                let selection =
                    self.hvac
                        .speed_selection_with_zone_temp(1.0, Some(zone.temperature_c), false);
                (selection.speed_index, selection.speed_frac)
            };
        // The bracket's stage count is the cooling capacity ladder's length:
        // `n_speed_stages()` reports one for `VariableSpeedIdeal`, which would
        // collapse every fractional blend onto the low stage.
        let num_speeds = self.hvac.config.cooling_capacities_w.len().max(1);
        let is_ideal_discrete = is_discrete_speed_mode && num_speeds > 1 && ideal_request_active;
        let is_ideal_bracket_reselected = is_ideal_variable_speed || is_ideal_discrete;
        let mut variable_selection = SpeedSelection {
            speed_index,
            speed_frac,
            part_load_ratio: self.hvac.runtime.duty_cycle.clamp(0.0, 1.0),
        };
        let mut ideal_max_capacity_w = 0.0_f64;
        let (mut stage_cap_w, mut stage_eir, mut variable_plr) =
            match self.hvac.config.speed_control_mode {
                SpeedControlMode::VariableSpeedIdeal => {
                    self.variable_speed_point(variable_selection)
                }
                SpeedControlMode::MultiSpeedInterpolated => (
                    self.hvac.interpolated_capacity(
                        &self.hvac.config.cooling_capacities_w,
                        speed_index,
                        speed_frac,
                    ),
                    self.hvac.interpolated_eir(speed_index, speed_frac),
                    self.hvac.runtime.duty_cycle.clamp(0.0, 1.0),
                ),
                _ => (
                    HvacEquipment::capacity_at_stage(
                        &self.hvac.config.cooling_capacities_w,
                        speed_index,
                    ),
                    self.hvac.eir_at_stage(speed_index),
                    self.hvac.runtime.duty_cycle.clamp(0.0, 1.0),
                ),
            };

        let source_temp_c = self.source_temp.compute(env);

        // Evaluate (or reuse from the condition-keyed preview cache) every
        // stage coil once on stack arrays when the ideal path owns this step,
        // then solve the exact net-sensible inverse and keep the selected
        // bracket's stage coils for `calculate_performance`.
        let mut ideal_eval = None;
        let mut ideal_outcome = None;
        let mut ideal_duct_fallback: Option<StaticDuctFallback> = None;
        let zone_wb_c = if ideal_request_active {
            let (wb, eval, outcome, fallback) = self.evaluate_ideal_cooling_outcome(
                IdealCoolingConditions {
                    env,
                    zone_id,
                    zone,
                    num_speeds,
                    source_temp_c,
                    damper_position_fraction,
                },
                dt_min,
                IdealCoolingPreview::Request {
                    pre_dse_w: -pre_dse_ideal_net_sensible_w,
                },
            )?;
            let outcome = forced_ideal_solution.map_or(outcome, |solution| IdealCoolingOutcome {
                solution: Some(solution),
                max_net_sensible_w: solution.net_sensible_w.max(0.0),
            });
            ideal_eval = Some(eval);
            ideal_outcome = Some(outcome);
            ideal_duct_fallback = fallback;
            wb
        } else {
            let pressure_pa = env.weather.pressure_pa();
            let wb = hares_physics::psychrometrics::zone_wet_bulb_c(zone, pressure_pa);
            if !wb.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "zone {zone_id:?} wet_bulb_c must be finite before HVAC cooling step"
                )));
            }
            wb
        };
        let (mut flow_m3_s_for_fan, mut coil_entering_db_c) =
            self.coil_entering_flow_and_db(stage_cap_w, zone, env);
        let mut coil_entering_wb_c =
            Self::coil_entering_wb(coil_entering_db_c, zone_wb_c, zone, env);
        let ideal_solution = ideal_outcome.and_then(|outcome| outcome.solution);

        let mut ideal_reselected_fan_power_w = None;
        let reselected_speed = if is_ideal_bracket_reselected {
            let eval = ideal_eval
                .as_ref()
                .expect("ideal reselection evaluates the stage ladder");
            let selection = match ideal_solution {
                Some(solution) => SpeedSelection {
                    speed_index: solution.speed_index.min(eval.count.saturating_sub(1)),
                    speed_frac: solution.speed_frac,
                    part_load_ratio: solution.part_load_ratio,
                },
                None => SpeedSelection {
                    speed_index: 0,
                    speed_frac: 0.0,
                    part_load_ratio: 0.0,
                },
            };
            variable_selection = selection;
            ideal_max_capacity_w = eval.max_capacity_w;
            speed_index = variable_selection.speed_index;
            speed_frac = variable_selection.speed_frac;
            if is_ideal_variable_speed {
                (stage_cap_w, stage_eir, variable_plr) =
                    self.variable_speed_point(variable_selection);
            } else {
                stage_cap_w = self.hvac.interpolated_capacity(
                    &self.hvac.config.cooling_capacities_w,
                    speed_index,
                    variable_selection.speed_frac,
                );
                stage_eir = self
                    .hvac
                    .interpolated_eir(speed_index, variable_selection.speed_frac);
            }
            // Re-derive the coil entering flow and dry-bulb at the reselected
            // stage, then blend the curves by the reselected `speed_frac`. The
            // wet-bulb only re-solves when the reselected dry-bulb actually
            // moved; a bit-identical dry-bulb keeps the first selection's
            // wet-bulb (itself exact, by the same determinism the initial
            // reuse relies on).
            let capacities = &self.hvac.config.cooling_capacities_w;
            let low = variable_selection.speed_index.min(num_speeds - 1);
            let high = (variable_selection.speed_index + 1).min(num_speeds - 1);
            let cap_nom_low_w = capacities.get(low).copied().unwrap_or(0.0);
            let cap_nom_high_w = capacities.get(high).copied().unwrap_or(0.0);
            let blended_fan_power_w = self.hvac.blend_discrete_stage_fan_power_w(
                cap_nom_low_w,
                cap_nom_high_w,
                variable_selection.speed_frac,
            );
            ideal_reselected_fan_power_w = Some(blended_fan_power_w);
            let (new_flow_m3_s_for_fan, new_coil_db_c) = self
                .coil_entering_flow_and_db_with_fan_power(
                    stage_cap_w,
                    blended_fan_power_w,
                    zone,
                    env,
                );
            flow_m3_s_for_fan = new_flow_m3_s_for_fan;
            if new_coil_db_c.to_bits() != coil_entering_db_c.to_bits() {
                coil_entering_db_c = new_coil_db_c;
                coil_entering_wb_c = Self::coil_entering_wb(new_coil_db_c, zone_wb_c, zone, env);
            }
            Some((
                variable_selection.speed_index,
                variable_selection.speed_frac,
            ))
        } else {
            None
        };
        if !is_ideal_bracket_reselected && ideal_request_active {
            let selection = ideal_solution;
            speed_index = selection.map_or(0, |solution| solution.speed_index);
            speed_frac = selection.map_or(0.0, |solution| solution.speed_frac);
            variable_selection = SpeedSelection {
                speed_index,
                speed_frac,
                part_load_ratio: selection.map_or(0.0, |solution| solution.part_load_ratio),
            };
            if let Some(eval) = ideal_eval.as_ref() {
                ideal_max_capacity_w = eval.max_capacity_w;
            }
        }
        let (eval_speed_frac, clamp_speed_frac) = if is_ideal_bracket_reselected {
            (variable_selection.speed_frac, variable_selection.speed_frac)
        } else {
            (self.hvac.curve_interpolation_frac(speed_frac), speed_frac)
        };
        // OCHRE HVAC.py:1044-1050: blend the bracket's capacity and EIR curves
        // by `speed_frac`, reading only the low stage when the weight is zero.
        let cap_eval = self.hvac.interpolated_biquadratic(
            speed_index * 2,
            eval_speed_frac,
            num_speeds,
            coil_entering_wb_c,
            source_temp_c,
            self.flow_fraction_correction,
        );
        let eir_eval = self.hvac.interpolated_biquadratic(
            speed_index * 2 + 1,
            eval_speed_frac,
            num_speeds,
            coil_entering_wb_c,
            source_temp_c,
            self.flow_fraction_correction,
        );
        let cap_ratio = cap_eval.flow_adjusted;
        let eir_ratio_base = eir_eval.flow_adjusted;

        // Derive PLR: from the solver's ideal capacity or the thermostat duty
        // fallback. The duty cycle the step reads back is returned so the
        // caller applies the runtime write. A discrete
        // multi-stage ideal bracket blends the adjacent stages' corrected
        // capacities extensively, and its full-on brackets carry the
        // capacity-weighted EIR and blended stage fan power.
        let (steady_capacity_w, discrete_stage_blend) = if is_ideal_discrete {
            let capacities = &self.hvac.config.cooling_capacities_w;
            let low = speed_index.min(num_speeds - 1);
            let high = (speed_index + 1).min(num_speeds - 1);
            let cap_nom_low_w = capacities.get(low).copied().unwrap_or(0.0);
            let cap_nom_high_w = capacities.get(high).copied().unwrap_or(0.0);
            let (low_corrected_capacity_w, high_corrected_capacity_w) =
                if let (Some(eval), Some(_)) = (ideal_eval.as_ref(), ideal_solution) {
                    (
                        eval.stages[low.min(eval.count - 1)].capacity_w,
                        eval.stages[high.min(eval.count - 1)].capacity_w,
                    )
                } else {
                    (
                        (cap_nom_low_w * cap_eval.flow_adjusted_low).max(0.0),
                        (cap_nom_high_w * cap_eval.flow_adjusted_high).max(0.0),
                    )
                };
            let steady_capacity_w = blend_discrete_stage_rate(
                low_corrected_capacity_w,
                high_corrected_capacity_w,
                eval_speed_frac,
            );
            let is_full_on = eval_speed_frac > 0.0
                || speed_index >= num_speeds - 1
                || variable_selection.part_load_ratio >= 1.0;
            let blend = is_full_on.then(|| {
                let eir_low = self.hvac.eir_at_stage(low) * eir_eval.flow_adjusted_low;
                let eir_high = self.hvac.eir_at_stage(high) * eir_eval.flow_adjusted_high;
                let effective_eir = blend_discrete_stage_capacity_weighted(
                    low_corrected_capacity_w,
                    eir_low,
                    high_corrected_capacity_w,
                    eir_high,
                    eval_speed_frac,
                );
                DiscreteStageBlend {
                    low_corrected_capacity_w,
                    high_corrected_capacity_w,
                    effective_eir,
                    fan_power_w: ideal_reselected_fan_power_w.unwrap_or_else(|| {
                        self.hvac.blend_discrete_stage_fan_power_w(
                            cap_nom_low_w,
                            cap_nom_high_w,
                            eval_speed_frac,
                        )
                    }),
                }
            });
            (steady_capacity_w, blend)
        } else if ideal_request_active {
            if let Some(eval) = ideal_eval.as_ref() {
                let low = speed_index.min(eval.count.saturating_sub(1));
                let high = (speed_index + 1).min(eval.count.saturating_sub(1));
                let low_capacity_w = eval.stages[low].capacity_w;
                let high_capacity_w = eval.stages[high].capacity_w;
                let bracket_weight = if is_ideal_variable_speed {
                    eval_speed_frac
                } else {
                    0.0
                };
                (
                    blend_discrete_stage_rate(low_capacity_w, high_capacity_w, bracket_weight),
                    None,
                )
            } else {
                ((stage_cap_w * cap_ratio).max(0.0), None)
            }
        } else {
            ((stage_cap_w * cap_ratio).max(0.0), None)
        };
        // Before this step's solve arrives, an active ideal multi-stage
        // preview still needs the ladder's available capacity: the previous
        // bracket may clamp to zero even though the request will interpolate
        // into a delivering higher stage. Resolve that fallback only when
        // needed.
        let needs_pre_solve_ladder = (is_variable_speed
            || (is_discrete_speed_mode && self.use_ideal && num_speeds > 1))
            && !is_ideal_bracket_reselected
            && steady_capacity_w <= 0.0;
        if needs_pre_solve_ladder {
            let (corrected, populated) = self.hvac.curve_corrected_ladder(
                false,
                coil_entering_wb_c,
                source_temp_c,
                self.flow_fraction_correction,
            );
            ideal_max_capacity_w = populated
                .checked_sub(1)
                .map(|top| corrected[top])
                .unwrap_or(0.0);
        }
        // An arrived ideal request is authoritative: a zero or wrong-sign
        // request holds the coil off rather than falling through to the
        // committed thermostat duty. A cooling-sign request whose routing
        // inverts to zero (a non-positive DSE) holds off the same way.
        let ideal_request_holds_off = self.use_ideal
            && ((ideal_capacity_signal_arrived && ideal_capacity_w >= -f64::EPSILON)
                || (ideal_capacity_w < -f64::EPSILON
                    && pre_dse_ideal_net_sensible_w >= -f64::EPSILON));
        let (plr, duty_cycle) = if ideal_request_holds_off {
            (0.0, 0.0)
        } else if is_variable_speed {
            let duty_cycle = if is_ideal_variable_speed {
                variable_selection.part_load_ratio
            } else {
                self.hvac.runtime.duty_cycle
            };
            (variable_plr, duty_cycle)
        } else if is_ideal_discrete || (self.use_ideal && ideal_request_active) {
            let plr = variable_selection.part_load_ratio;
            (plr, plr)
        } else {
            (
                self.hvac.runtime.duty_cycle.clamp(0.0, 1.0),
                self.hvac.runtime.duty_cycle,
            )
        };

        let precomputed_coils = ideal_solution.and_then(|_| {
            ideal_eval.as_ref().and_then(|eval| {
                let count = eval.count.max(1);
                let index = speed_index.min(count - 1);
                let high = (index + 1).min(count - 1);
                eval.coils[index].map(|coil_lo| {
                    let coil_hi = if eval_speed_frac > 0.0 && high > index {
                        eval.coils[high]
                    } else {
                        None
                    };
                    (coil_lo, coil_hi)
                })
            })
        });
        let selected_ideal_total_before_startup_w = if is_ideal_variable_speed {
            ideal_solution.map(|solution| solution.total_before_startup_w)
        } else {
            None
        };
        let ideal_blower_fan_power_w = if is_ideal_variable_speed {
            ideal_solution.map(|solution| solution.blower_full_on_w)
        } else {
            None
        };

        Ok(CoilCapacityPoint {
            speed_index,
            eval_speed_frac,
            clamp_speed_frac,
            num_speeds,
            stage_eir,
            flow_m3_s_for_fan,
            coil_entering_db_c,
            cap_eval,
            eir_ratio_base,
            plr,
            duty_cycle,
            reselected_speed,
            steady_capacity_w,
            is_ideal_variable_speed,
            is_ideal_discrete,
            ideal_max_capacity_w,
            selected_ideal_total_before_startup_w,
            ideal_blower_fan_power_w,
            precomputed_coils,
            discrete_stage_blend,
            damper_position_fraction,
            ideal_duct_fallback,
            high_side_clamped: cap_eval.high_side_clamped || eir_eval.high_side_clamped,
        })
    }

    fn calculate_performance(
        &mut self,
        env: &EnvironmentState,
        dt_min: f64,
    ) -> crate::Result<PerformanceResult> {
        let zone_id = self.hvac.config.served_zone()?;
        let zone = lookup_zone(env, zone_id)?;
        self.telemetry.set_existing_cached(
            &mut self
                .telemetry_caches
                .helpers
                .high_side_curve_clamped_speed_frac,
            tk::HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC,
            0.0,
        );

        let point = self.resolve_coil_capacity_point(env, dt_min)?;
        // Apply the runtime writes the pure resolution returned: the
        // reselected bracket (when an ideal multi-stage path chose one) and
        // the duty cycle the step's fan and economizer read.
        if let Some((speed_index, speed_frac)) = point.reselected_speed {
            self.hvac.commit_speed_selection(SpeedSelection {
                speed_index,
                speed_frac,
                part_load_ratio: point.plr,
            });
        }
        self.hvac.runtime.duty_cycle = point.duty_cycle;
        publish_high_side_curve_clamp(
            &mut self.telemetry,
            &mut self.telemetry_caches.helpers,
            "cooling",
            point.high_side_clamped,
            point.speed_index,
            point.num_speeds,
            point.clamp_speed_frac,
        );

        let speed_index = point.speed_index;
        let eval_speed_frac = point.eval_speed_frac;
        let stage_eir = point.stage_eir;
        let coil_entering_db_c = point.coil_entering_db_c;
        let cap_eval = point.cap_eval;
        let eir_ratio_base = point.eir_ratio_base;
        let plr = point.plr;
        let steady_capacity_w = point.steady_capacity_w;
        let flow_m3_s_for_fan = point.flow_m3_s_for_fan;
        let discrete_stage_blend = point.discrete_stage_blend;

        // Every mode evaluates its own stage's PLF, variable-speed included:
        // Stage 0 cycling reads the resolved per-stage PLF curve, while the
        // no-curve variable-speed unit keeps PLF == 1.0 (its Cd is 0.0). A
        // full-on discrete multi-stage bracket switches stages instead of
        // cycling, so its PLF is unconditionally 1.0 even when a resolved PLR
        // curve would evaluate away from unity at PLR 1.0.
        let plf = if discrete_stage_blend.is_some() {
            self.hvac.runtime.plf_state = 1.0;
            1.0
        } else {
            self.hvac.part_load_factor_for_stage(plr, speed_index)
        };

        let staged_capacity_w = self.hvac.apply_startup_capacity_degradation(
            steady_capacity_w,
            dt_min,
            point.duty_cycle > 0.0,
        );
        let startup_multiplier = if steady_capacity_w > 0.0 {
            staged_capacity_w / steady_capacity_w
        } else {
            1.0
        };
        // OCHRE HVAC.py:445-448 -- clip to rated_max * ext_capacity_frac.
        let capacity_ceiling = steady_capacity_w * self.hvac.control.max_capacity_fraction;
        // The variable-speed ideal path delivers the exact bracket root's
        // capacity: the reselected bracket's curves supply the EIR and PLF
        // operating point, while the inversion's selected total capacity
        // T = startup * min(b(f), cap_pre_startup) is what the coil delivers
        // to meet the net-sensible request. Startup degradation scales the
        // request exactly as it scales every other path.
        let total_capacity_w = if point.is_ideal_variable_speed {
            let ideal_ceiling =
                point.ideal_max_capacity_w * self.hvac.control.max_capacity_fraction;
            point
                .selected_ideal_total_before_startup_w
                .unwrap_or(0.0)
                .clamp(0.0, ideal_ceiling)
                * startup_multiplier
        } else if point.is_ideal_discrete {
            // Discrete ideal delivery uses the selected bracket's extensive
            // capacity and PLR. The ladder-wide ceiling applies the external
            // capacity limit once, including below Stage 0: clipping against
            // the low stage's already-limited PLR basis would apply it twice.
            let ideal_ceiling =
                point.ideal_max_capacity_w * self.hvac.control.max_capacity_fraction;
            (steady_capacity_w * plr).clamp(0.0, ideal_ceiling) * startup_multiplier
        } else {
            (staged_capacity_w * plr).max(0.0).min(capacity_ceiling)
        };

        // The economizer's free-cooling credit: the damper's outdoor air's
        // sensible cooling at the step's own damper position, the minimum
        // position's IAQ flow included, defers the DX stage load by itself
        // (one flow, one load: the same value the port's cooling
        // contribution nets and the telemetry reports). The credit uses the
        // outdoor-condition density. A cooling call pins the zone at or
        // above (setpoint − hysteresis) while the damper's changeover
        // requires the outdoor air below the changeover setpoint, so the
        // driving difference, and with it the credit, dominates the
        // fan's waste heat on every cooling step; when the credit covers
        // the whole stage load the compressor's draw falls to zero while
        // the fan keeps running. The damper's flow is fan-driven: the
        // fan's on-fraction is this step's part-load ratio (the same duty
        // the blower's draw follows), so a zero-duty step (the
        // thermostat's latched hold) moves no outdoor air.
        let total_capacity_pre_econ_w = total_capacity_w;
        let economizer_credit_w = match &self.economizer {
            Some(econ) => {
                let oa_flow_m3_s = self.damper_position_fraction * econ.damper.design_oa_flow_m3_s;
                if oa_flow_m3_s > 0.0 {
                    let rho = hares_physics::air_properties::moist_air_density_kg_m3(
                        env.weather.pressure_pa(),
                        env.weather.outdoor_temp_c,
                        env.weather.outdoor_humidity_ratio,
                    );
                    (rho * oa_flow_m3_s
                        * hares_physics::constants::CP_DRY_AIR_J_KG_K
                        * (zone.temperature_c - env.weather.outdoor_temp_c)
                        * plr)
                        .max(0.0)
                } else {
                    0.0
                }
            }
            None => 0.0,
        };
        let total_capacity_w = (total_capacity_w - economizer_credit_w).max(0.0);
        // The applied credit is the stage load's actual reduction: the
        // credit the OA delivery answers, never more than the stage
        // carried.
        let economizer_credit_applied_w = total_capacity_pre_econ_w - total_capacity_w;

        let flow_m3_s = flow_m3_s_for_fan;

        // RTF = PLR / PLF, clamped to [0, 1]; a zero PLF falls back to 1.0
        // rather than dividing by zero. When the economizer carries part of
        // the stage load, the compressor runs only for the residual DX load
        // fraction: a fully covered load reports 0.0 so crankcase, telemetry,
        // and companion interlock see the compressor off. Non-economizer steps
        // keep the exact pre-economizer formula bit for bit.
        let base_rtf = if plf > 0.0 {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let rtf = if economizer_credit_applied_w > 0.0 {
            (base_rtf * (total_capacity_w / total_capacity_pre_econ_w)).clamp(0.0, 1.0)
        } else {
            base_rtf
        };

        // The coil's steady full-on SHR is an intensive property: it is
        // evaluated at the bracket's full-on stage capacity, airflow and Ao
        // at the step's entering air, and is independent of the delivered
        // part-load capacity, startup ramp, economizer credit and space
        // fraction applied around it. A zero delivered capacity (the
        // thermostat's latched hold or the economizer's free-cooling credit
        // covering the whole stage load) has no coil operation: no
        // dehumidification and no coil temperature drop.
        let coil = if total_capacity_w <= 0.0 {
            CoilResult {
                shr: 1.0,
                adp_temp_c: coil_entering_db_c,
                bypass_factor: 1.0,
                supply_temp_c: coil_entering_db_c,
            }
        } else if let Some((coil_lo, coil_hi)) = point.precomputed_coils.as_ref() {
            Self::blended_bracket_coil(
                coil_lo,
                coil_hi.as_ref(),
                eval_speed_frac,
                discrete_stage_blend.as_ref(),
            )
        } else {
            let (coil_lo, coil_hi) = self.steady_full_on_stage_coils(
                coil_entering_db_c,
                zone.humidity_ratio,
                env.weather.pressure_kpa,
                speed_index,
                eval_speed_frac,
                &cap_eval,
            )?;
            Self::blended_bracket_coil(
                &coil_lo,
                coil_hi.as_ref(),
                eval_speed_frac,
                discrete_stage_blend.as_ref(),
            )
        };
        let shr = coil.shr.clamp(0.0, 1.0);
        let supply_temp_c = coil.supply_temp_c;
        self.last_adp_c = coil.adp_temp_c;
        self.last_bypass_factor = coil.bypass_factor;

        self.hvac.config.shr = shr;

        // Return gross (pre-DSE) sensible/latent. The service boundary applies
        // the bus availability before zone_heat_fractions distributes the served
        // output to conditioned and duct zones.
        let (sensible_cooling_w, latent_cooling_w) =
            self.hvac.sensible_latent_from_shr(total_capacity_w);

        let compressor_w = match &discrete_stage_blend {
            Some(blend) => (total_capacity_w * blend.effective_eir).max(0.0),
            None => {
                // EIR curve: divide by PLF, so a lower PLF (more cycling)
                // means worse efficiency.
                let eir_ratio = if plf > 0.0 {
                    eir_ratio_base / plf
                } else {
                    eir_ratio_base
                };
                (total_capacity_w * stage_eir * eir_ratio).max(0.0)
            }
        };
        let full_on_blower_fan_w = match &discrete_stage_blend {
            Some(blend) => blend.fan_power_w,
            None => point
                .ideal_blower_fan_power_w
                .unwrap_or_else(|| self.hvac.fan_power_w(flow_m3_s)),
        };
        let fan_w = match &discrete_stage_blend {
            Some(blend) => blend.fan_power_w,
            None => full_on_blower_fan_w * plr,
        };
        let ideal_request_has_no_solution = self.use_ideal
            && self.ideal_capacity_w < -f64::EPSILON
            && self.hvac.pre_dse_capacity_w(self.ideal_capacity_w) < -f64::EPSILON
            && plr <= 0.0;
        let dynamic_duct = if self.hvac.dynamic_ducts_active() {
            if ideal_request_has_no_solution {
                // The hold-off applies before selecting live or static-fallback
                // duct delivery: both resolutions must take the same off-step
                // bookkeeping when the inverse found no cooling work to do.
                Some(DynamicCoolingCommit::HeldOff)
            } else if let Some(fallback) = point.ideal_duct_fallback {
                Some(DynamicCoolingCommit::StaticFallback {
                    served_fraction: fallback.served_fraction,
                    duct_loss_fraction: fallback.duct_loss_fraction,
                })
            } else {
                match self.hvac.resolve_dynamic_duct_base(env)? {
                    super::duct_distribution::DynamicDuctBase::StaticFallback {
                        served_fraction,
                        duct_loss_fraction,
                    } => Some(DynamicCoolingCommit::StaticFallback {
                        served_fraction,
                        duct_loss_fraction,
                    }),
                    super::duct_distribution::DynamicDuctBase::Dynamic(_) => {
                        let ideal_ceiling =
                            point.ideal_max_capacity_w * self.hvac.control.max_capacity_fraction;
                        let on_cycle_capacity_pre_econ = if (point.is_ideal_variable_speed
                            || point.is_ideal_discrete)
                            && plr >= 1.0
                        {
                            total_capacity_pre_econ_w
                        } else if point.is_ideal_variable_speed || point.is_ideal_discrete {
                            staged_capacity_w.min(startup_multiplier * ideal_ceiling)
                        } else {
                            staged_capacity_w.min(capacity_ceiling)
                        };
                        let (economizer_full_w, oa_fan_full_w) = self
                            .ideal_full_on_economizer_terms(
                                zone,
                                env,
                                self.damper_position_fraction,
                            );
                        let coil_on = (on_cycle_capacity_pre_econ - economizer_full_w).max(0.0);
                        let econ_applied_on = on_cycle_capacity_pre_econ - coil_on;
                        let on_cycle_coil_econ_cooling_w = shr * coil_on + econ_applied_on;
                        let flow_at_stage_m3_s =
                            self.selected_stage_flow_m3_s(speed_index, eval_speed_frac);
                        Some(DynamicCoolingCommit::Dynamic {
                            flow_m3_s: flow_at_stage_m3_s,
                            on_cycle_coil_econ_cooling_w,
                            full_on_fan_heat_w: full_on_blower_fan_w + oa_fan_full_w,
                        })
                    }
                }
            }
        } else {
            None
        };

        Ok(PerformanceResult {
            sensible_cooling_w,
            latent_cooling_w,
            compressor_w,
            fan_w,
            shr,
            supply_temp_c,
            rtf,
            economizer_credit_w: economizer_credit_applied_w,
            duct_runtime_fraction: base_rtf,
            dynamic_duct,
            held_off: ideal_request_has_no_solution,
        })
    }

    /// Evaluate the coil's steady full-on SHR and diagnostics for the two
    /// stages of the step's bracket.
    ///
    /// Each stage is evaluated at its own full-on capacity paired with that
    /// stage's airflow and Ao, at the common post-fan-shaft-heat entering air,
    /// and is independent of the delivered part-load capacity. A fractional
    /// multi-speed bracket (`speed_frac > 0.0` between two distinct stages)
    /// returns both evaluations for the caller to blend; other brackets return
    /// the low stage alone. The stage multipliers arrive pre-evaluated on
    /// `cap_eval`, so evaluating both stages makes no extra curve calls and
    /// allocates nothing.
    fn steady_full_on_stage_coils(
        &self,
        coil_entering_db_c: f64,
        w_in: f64,
        pressure_kpa: f64,
        speed_index: usize,
        speed_frac: f64,
        cap_eval: &BiquadraticStageEvaluation,
    ) -> crate::Result<(CoilResult, Option<CoilResult>)> {
        let capacities = &self.hvac.config.cooling_capacities_w;
        let num_speeds = capacities.len().max(1);
        let lo = speed_index.min(num_speeds - 1);
        let hi = (speed_index + 1).min(num_speeds - 1);
        let cap_lo = capacities.get(lo).copied().unwrap_or(0.0);
        let coil_lo = calculate_shr(
            coil_entering_db_c,
            w_in,
            pressure_kpa,
            (cap_lo * cap_eval.flow_adjusted_low).max(0.0),
            self.hvac.airflow_m3_s_for_capacity_w(cap_lo),
            self.ao_for_speed(lo),
        )?;
        if speed_frac > 0.0 && hi > lo {
            let cap_hi = capacities.get(hi).copied().unwrap_or(0.0);
            let coil_hi = calculate_shr(
                coil_entering_db_c,
                w_in,
                pressure_kpa,
                (cap_hi * cap_eval.flow_adjusted_high).max(0.0),
                self.hvac.airflow_m3_s_for_capacity_w(cap_hi),
                self.ao_for_speed(hi),
            )?;
            Ok((coil_lo, Some(coil_hi)))
        } else {
            Ok((coil_lo, None))
        }
    }

    fn compute_coil_ao(&mut self, rated_shr: f64) -> crate::Result<()> {
        self.coil_ao_by_stage = compute_coil_ao_by_stage(
            &self.hvac.config.cooling_capacities_w,
            self.hvac.config.airflow_m3_s_per_w,
            rated_shr,
            &self.stage_shrs,
        )?;
        Ok(())
    }

    fn ao_for_speed(&self, speed_index: usize) -> f64 {
        if self.coil_ao_by_stage.is_empty() {
            return 10.0;
        }
        self.coil_ao_by_stage[speed_index.min(self.coil_ao_by_stage.len() - 1)]
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &AirConditionerState {
                mode: self.hvac.thermostat_fsm.mode,
                duty_cycle: self.hvac.runtime.duty_cycle,
                last_mode_switch_at: self.hvac.thermostat_fsm.last_mode_switch_at,
                mode_start_at: self.hvac.thermostat_fsm.mode_start_at,
                runtime_setpoints: self.hvac.thermostat_fsm.runtime_setpoints,
                operating_mode: self.operating_mode,
                run_time_s: self.run_time_s,
                cycle_on_steps: self.cycle_on_steps,
                cycle_off_steps: self.cycle_off_steps,
                crankcase_heater_on: self.crankcase_heater_on,
                startup_c_d: self.hvac.runtime.startup.c_d,
                startup_time_since_start_min: self.hvac.runtime.startup.time_since_start_min,
                startup_was_on: self.hvac.runtime.startup.was_on,
                startup_reset_count: self.hvac.runtime.startup.reset_count,
                plf_state: self.hvac.runtime.plf_state,
                last_speed_index: self.hvac.runtime.last_speed_index,
                last_speed_frac: self.hvac.runtime.last_speed_frac,
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                last_nominal_draw_w: self.last_nominal_draw_w,
                sensible_cooling_w: self.telemetry.get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0),
                latent_cooling_w: self.telemetry.get(tk::LATENT_COOLING_W).unwrap_or(0.0),
                // The key's presence is the cooled marker: an absent key
                // (the unit has never cooled) saves `None`, a present one
                // the last cooling step's value.
                shr: self.telemetry.get(tk::SHR),
                ctrl_duty_cycle: self.ctrl_duty_cycle,
                ctrl_power_limit_w: if self.ctrl_power_limit_w.is_finite() {
                    Some(self.ctrl_power_limit_w)
                } else {
                    None
                },
                ctrl_mode_override: self.ctrl_mode_override,
                dr_level: self.dr_level,
                dr_setpoint_offset_c: self.dr_setpoint_offset_c,
                dr_load_fraction: self.dr_load_fraction,
                dr_duty_cycle: self.dr_duty_cycle,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                last_adp_c: self.last_adp_c,
                last_bypass_factor: self.last_bypass_factor,
                thermostat_hysteresis_c: self.hvac.thermostat_fsm.thermostat.hysteresis_c,
                controller: HvacControllerSnapshot::new(
                    self.hvac.controller,
                    self.hvac.thermostat_fsm.configured_hysteresis_c(),
                ),
                time_at_current_speed_s: self.hvac.runtime.time_at_current_speed_s,
                min_on_time_s: self.hvac.thermostat_fsm.min_on_time_s,
                min_off_time_s: self.hvac.thermostat_fsm.min_off_time_s,
                duct: self.hvac.duct_checkpoint_snapshot(),
            },
            AC_CHECKPOINT_VERSION,
            "AirConditioner",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::Bool(self.hvac.force_ideal_capacity),
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "AirConditioner", self.descriptor.id, |snap| {
            let force_ideal_capacity = snap.extra_bool("AirConditioner", self.descriptor.id)?;
            self.load_state(&snap.checkpoint)?;
            self.hvac.force_ideal_capacity = force_ideal_capacity;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: AirConditionerState = load_versioned(
            state,
            AC_CHECKPOINT_VERSION,
            "AirConditioner",
            self.descriptor.id,
        )?;
        let (duct, duct_modified) = match decoded.duct {
            Some(snapshot) => (self.hvac.validate_duct_snapshot(snapshot)?, true),
            None => (self.hvac.validate_initial_duct_snapshot()?, false),
        };
        decoded
            .controller
            .metadata()
            .validate_remote_dr_support(self.supports_remote_dr())?;
        super::helpers::validate_checkpointed_dr_duration_s(
            decoded.dr_duration_remaining_s,
            &self.descriptor.name,
        )?;
        self.hvac.thermostat_fsm.restore_band_state(
            decoded.controller.configured_hysteresis_c(),
            decoded.thermostat_hysteresis_c,
            decoded.runtime_setpoints,
        )?;
        // Every fallible check has passed; commit the decoded state.
        // Sequential-allocation mode is re-applied by the dwelling at roster
        // freeze; a restored unit must not carry the replaced run's mode.
        self.hvac.force_ideal_capacity = false;
        // Transient control state is not checkpointed: a restored unit must
        // resolve its own current-step schedules and solver dispatch without
        // retaining a preview, capacity request, load fraction, or parked error
        // from the replaced run's unfinished step.
        self.preview_thermostat_mode = None;
        self.step_cooling_call = false;
        Self::clear_ideal_stage_cache(&mut self.ideal_stage_cache);
        self.ideal_capacity_w = 0.0;
        self.ideal_capacity_signal_arrived = false;
        self.ctrl_load_fraction = 1.0;
        self.hvac.clear_control_preparation();
        self.hvac.clear_duct_step_context();
        let _ = self.hvac.take_control_error();
        if duct_modified {
            self.hvac.commit_duct_snapshot(duct);
        } else {
            self.hvac.commit_initial_duct_snapshot(duct);
        }
        self.hvac.rebuild_thermal_ports(&mut self.ports, true);
        self.hvac.thermostat_fsm.mode = decoded.mode;
        self.hvac.runtime.duty_cycle = decoded.duty_cycle;
        self.hvac.thermostat_fsm.last_mode_switch_at = decoded.last_mode_switch_at;
        self.hvac.thermostat_fsm.mode_start_at = decoded.mode_start_at;
        self.hvac.thermostat_fsm.runtime_setpoints = decoded.runtime_setpoints;
        self.operating_mode = decoded.operating_mode;
        self.run_time_s = decoded.run_time_s;
        self.cycle_on_steps = decoded.cycle_on_steps;
        self.cycle_off_steps = decoded.cycle_off_steps;
        self.crankcase_heater_on = decoded.crankcase_heater_on;
        // Crankcase draw and the delivered compressor runtime fraction are
        // recomputed by the next step; never restore transient values.
        self.crankcase_heater_w = 0.0;
        self.last_cooling_rtf = 0.0;
        self.hvac.runtime.startup.c_d = decoded.startup_c_d;
        self.hvac.runtime.startup.time_since_start_min = decoded.startup_time_since_start_min;
        self.hvac.runtime.startup.was_on = decoded.startup_was_on;
        self.hvac.runtime.startup.reset_count = decoded.startup_reset_count;
        self.hvac.runtime.plf_state = decoded.plf_state;
        self.hvac.runtime.last_speed_index = decoded.last_speed_index;
        self.hvac.runtime.last_speed_frac = decoded.last_speed_frac;
        // The moment's assembled base restores with the draw it un-scales:
        // the checkpoint publishes that draw, so a restored read divides by
        // the same composition the checkpoint ran. A non-finite or
        // non-positive report is no base (the aggregate's own acceptance
        // rule), never a division by a broken checkpoint value.
        self.last_nominal_draw_w = decoded
            .last_nominal_draw_w
            .filter(|nominal_w| nominal_w.is_finite() && *nominal_w > 0.0);
        // The restored state's SHR is `None` until the unit's first cooling
        // step, as the continuous path's is: the last computed value rides
        // only when a cooled step produced one, and a never-cooled unit
        // keeps the init-time coil state.
        if let Some(shr) = decoded.shr {
            self.hvac.config.shr = shr;
        }
        self.ctrl_duty_cycle = decoded.ctrl_duty_cycle;
        self.ctrl_power_limit_w = decoded.ctrl_power_limit_w.unwrap_or(f64::INFINITY);
        self.ctrl_mode_override = decoded.ctrl_mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_setpoint_offset_c = decoded.dr_setpoint_offset_c;
        self.dr_load_fraction = decoded.dr_load_fraction;
        self.dr_duty_cycle = decoded.dr_duty_cycle;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        self.last_adp_c = decoded.last_adp_c;
        self.last_bypass_factor = decoded.last_bypass_factor;
        self.hvac.controller = decoded.controller.metadata();
        self.hvac.runtime.time_at_current_speed_s = decoded.time_at_current_speed_s;
        self.hvac.thermostat_fsm.min_on_time_s = decoded.min_on_time_s;
        self.hvac.thermostat_fsm.min_off_time_s = decoded.min_off_time_s;

        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry.insert(tk::CRANKCASE_KW, 0.0);
        self.telemetry.insert(tk::DUCT_INFILTRATION_W, 0.0);
        self.telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
        self.telemetry
            .insert(tk::SENSIBLE_COOLING_W, decoded.sensible_cooling_w);
        self.telemetry
            .insert(tk::LATENT_COOLING_W, decoded.latent_cooling_w);
        // The step's own write: registered at the first cooled restore,
        // updated in place after, so the restored map carries the key only
        // when a cooling step produced a value: the null-until-first-
        // cooling timeline a continuously-run never-cooled unit holds. An
        // absent key leaves the map entirely: the checkpoint replaces the
        // pre-restore timeline, so loading a never-cooled blob into a unit
        // that cooled earlier must not keep the stale key.
        match decoded.shr {
            Some(shr) => self.telemetry.set_or_register(tk::SHR, shr),
            None => self.telemetry.unregister(tk::SHR),
        }
        self.telemetry
            .insert(tk::OPERATING_MODE, decoded.operating_mode.as_code());
        self.telemetry
            .insert(tk::SPEED_INDEX, decoded.last_speed_index as f64);
        self.telemetry
            .insert(tk::SPEED_FRAC, decoded.last_speed_frac);
        self.telemetry
            .insert(tk::PART_LOAD_FACTOR, decoded.plf_state);
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal where the checkpoint
        // carries the face: electric from `electric_w`, sensible/latent
        // cooling from their checkpointed values, mode from the
        // checkpointed `operating_mode` (the pair the step published was
        // guard-valid), speed from the restored `last_speed_index`,
        // setpoint from the restored thermostat state (mode-keyed, as the
        // step keys it). COP and the fan-heat share of the thermal output
        // are not checkpointed: COP publishes as 0.0 (the guard-allowed
        // not-yet-recomputed value, recomputed on the next step) and the
        // thermal output publishes the checkpointed sensible+latent sum
        // without the small fan-heat correction. `CoreOutput::default()`
        // (all fields `None`) violates the presence rules for every
        // declared capability
        // (ELECTRIC/HAS_MODE/THERMAL/HAS_SPEED/HAS_SETPOINT/HAS_COP/
        // REACTIVE) — the restore contract is that a checkpoint restores
        // a state `validate_core_contract` accepts.
        let sp = self.hvac.effective_setpoints();
        let active_setpoint_c = match decoded.operating_mode {
            OperatingMode::Heating => sp.heating_c,
            _ => sp.cooling_c,
        };
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(decoded.electric_w.max(0.0))),
                reactive_power_var: Some(0.0),
                fuel_w: None,
                thermal_output_w: Some(-(decoded.sensible_cooling_w + decoded.latent_cooling_w)),
                sensible_cooling_w: Some(-decoded.sensible_cooling_w),
                latent_cooling_w: Some(-decoded.latent_cooling_w),
            },
            state: CoreState {
                operating_mode: Some(decoded.operating_mode),
                soc: None,
                speed_index: Some(self.hvac.runtime.last_speed_index as u8),
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance {
                // The restore instant's COP: None while the restored mode is
                // idle (the next step recomputes it), the guard-allowed 0.0
                // while it is active, so the restored output stays one
                // `validate_core_contract` accepts.
                cop: decoded.operating_mode.is_active().then_some(0.0),
                main_power_w: None,
            },
        };

        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::DutyCycle { on_fraction, .. } => {
                self.ctrl_duty_cycle = *on_fraction;
            }
            ControlSignal::LoadFraction { fraction } => {
                self.ctrl_load_fraction = *fraction;
            }
            ControlSignal::PowerLimit { max_power_w, .. } => {
                self.ctrl_power_limit_w = *max_power_w;
            }
            ControlSignal::ModeOverride { mode } => {
                self.ctrl_mode_override = Some(*mode);
            }
            ControlSignal::ModeOverrideRelease => {
                self.ctrl_mode_override = None;
            }
            ControlSignal::DemandResponse { level, duration_s } => {
                let (level, duration_s) = demand_response_command(*level, *duration_s);
                self.apply_dr_level(level);
                self.dr_duration_remaining_s = duration_s;
            }
            ControlSignal::IdealCapacity { capacity_w, .. } => {
                // Solver-provided load: negative = cooling needed.
                self.ideal_capacity_w = *capacity_w;
                self.ideal_capacity_signal_arrived = true;
            }
            ControlSignal::MaxCapacityFraction { fraction } => {
                self.hvac.control.max_capacity_fraction = *fraction;
            }
            _ => {
                #[cfg(feature = "observe")]
                tracing::debug!(
                    signal_variant = ?signal,
                    equipment = %self.descriptor.equipment_type,
                    "control signal routed through hvac catch-all path",
                );
                self.hvac.apply_control_signal(signal)?;
            }
        }
        Ok(())
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        if !self.use_ideal {
            return None;
        }
        // The solver's gate reads the step's thermostat call, not the mode
        // the committing pass publishes. `prepare_control` previews the call
        // this step's commit would land on; when preparation early-exited (a
        // de-energized bus, a DR shed, an explicit Off, an OAT lockout) the
        // preview is absent and the thermostat's latched call stands, so a
        // control signal landing at the dispatch (a DR cancel, a setpoint
        // override) that flips the second control pass back to Cooling still
        // keeps the solve running for the call the dispatch may honor. The
        // idle mode a step publishes never reaches this read: every control
        // pass re-derives the call from the same preview or latch.
        let mode = self
            .preview_thermostat_mode
            .unwrap_or(self.hvac.thermostat_fsm.mode);
        if mode != ThermostatMode::Cooling {
            return None;
        }
        let setpoint = self.hvac.effective_setpoints().cooling_c + self.dr_setpoint_offset_c;
        self.hvac.config.zone_id.map(|zone| (zone, setpoint))
    }

    /// Whether an active demand-response setpoint offset suppresses cooling:
    /// the offset raises the effective setpoint above the zone temperature,
    /// so cooling is shed even though the base thermostat calls for it.
    fn cooling_dr_suppressed(&self, zone_temp_c: Option<f64>) -> bool {
        self.dr_setpoint_offset_c > 0.0
            && zone_temp_c.is_some_and(|temp_c| {
                temp_c <= self.hvac.effective_setpoints().cooling_c + self.dr_setpoint_offset_c
            })
    }

    /// Refresh the step-local forced-off state the ideal delivery predicate
    /// reads: a zero declared fraction, a de-energized bus, an unavailable
    /// cooling period, a load shed, a forced `Off`, an OAT lockout, or a
    /// demand-response suppression.
    fn refresh_control_forced_off(&mut self, env: &EnvironmentState, zone_temp_c: Option<f64>) {
        // A configured zero service is part of the forced-off state: the
        // declared fraction no longer scales the served surface, so this gate
        // is where the zero-fraction contract lives.
        self.hvac.control_forced_off = self.hvac.config.space_fraction <= 0.0
            || !env.grid.bus_energized(self.electrical_bus_id())
            || env.unavailable_periods.zeroes_space_cooling()
            || self.dr_load_fraction <= 0.0
            || self.ctrl_mode_override == Some(OperatingMode::Off)
            || env.weather.outdoor_temp_c < self.min_oat_cooling_c
            || self.cooling_dr_suppressed(zone_temp_c);
    }

    /// Pure Step 1c preview of the cooling unit's direct call, matching the
    /// committing [`Self::update_control`] decision without mutating state.
    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        let bus_id = self.electrical_bus_id();
        if !env.grid.bus_energized(bus_id)
            || env.unavailable_periods.zeroes_space_cooling()
            || self.dr_load_fraction <= 0.0
            || self.ctrl_mode_override == Some(OperatingMode::Off)
            || env.weather.outdoor_temp_c < self.min_oat_cooling_c
            || self.hvac.config.space_fraction <= 0.0
            || !self.hvac.has_served_zone_delivery()
            || self.hvac.control.max_capacity_fraction <= 0.0
            || self.ctrl_duty_cycle <= 0.0
            || self.ctrl_load_fraction <= 0.0
            || self.dr_duty_cycle <= 0.0
            || self.ctrl_power_limit_w <= 0.0
        {
            return false;
        }
        // The committing pass honors only a forced `Off`; any other override
        // falls through to the thermostat, so the preview reads the prepared
        // call rather than short-circuiting on the override.
        let zone_temp_c = self
            .hvac
            .config
            .zone_id
            .and_then(|zone| lookup_zone(env, zone).ok())
            .map(|zone| zone.temperature_c);
        if self.cooling_dr_suppressed(zone_temp_c) {
            return false;
        }
        // A coil whose curve clamps to zero at the current conditions cannot
        // deliver any cooling, so the preview reports no call even when the
        // thermostat has crossed its turn-on edge.
        // Preparation supplies the transient mode preview; a successful
        // commit replaces it with `step_cooling_call`.
        let cooling_call =
            self.preview_thermostat_mode == Some(ThermostatMode::Cooling) || self.step_cooling_call;
        cooling_call && self.coil_delivers_cooling(env)
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        _target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        self.use_ideal
            && solved_capacity_w < -1.0
            // The committing pass only cools when the thermostat calls
            // `Cooling`; a mid-band solve can request cooling the FSM has not
            // crossed the turn-on edge for, and that step commits `Off` and
            // delivers nothing.
            && self.step_cooling_call
            && self.hvac.config.space_fraction > 0.0
            && self.hvac.has_served_zone_delivery()
            && self.hvac.control.max_capacity_fraction > 0.0
            && !self.hvac.control_forced_off
            // The coil's delivered cooling is scaled by the actor-controlled
            // transient load and the power limit, so a zero multiplier
            // suppresses delivery even when the unit is not forced off.
            && self.ctrl_duty_cycle > 0.0
            && self.ctrl_load_fraction > 0.0
            && self.dr_duty_cycle > 0.0
            && self.ctrl_power_limit_w > 0.0
            && self.ideal_cooling_request_delivers(env, solved_capacity_w)
    }

    /// Whether the coil can deliver at the current conditions, resolved through
    /// the same [`CoilCapacityPoint`] the committing `calculate_performance`
    /// uses. Ideal mode requires positive reachable net sensible delivery;
    /// non-ideal mode requires positive curve-corrected coil capacity. An
    /// unreadable served zone fails closed. Pure.
    fn coil_delivers_cooling(&self, env: &EnvironmentState) -> bool {
        if self.use_ideal {
            return self.ideal_cooling_reachable(env);
        }
        let dt_min = env.time_step_secs() / 60.0;
        match self.resolve_coil_capacity_point(env, dt_min) {
            Ok(point) => {
                if point.steady_capacity_w <= 0.0 && point.ideal_max_capacity_w <= 0.0 {
                    return false;
                }
                if !self.hvac.dynamic_ducts_active() {
                    return true;
                }
                self.dynamic_coil_point_delivers(env, &point, dt_min)
            }
            Err(_) => false,
        }
    }

    /// Dynamic-duct delivery predicate for a resolved cooling point. Evaluate
    /// the same final airstream as the committing step after load, power-limit,
    /// voltage, and bus-availability composition. A missing context or invalid
    /// stage geometry fails closed.
    fn dynamic_coil_point_delivers(
        &self,
        env: &EnvironmentState,
        point: &CoilCapacityPoint,
        dt_min: f64,
    ) -> bool {
        let Ok(zone_id) = self.hvac.config.served_zone() else {
            return false;
        };
        let Ok(zone) = lookup_zone(env, zone_id) else {
            return false;
        };
        let shr = match point.precomputed_coils.as_ref() {
            Some((coil_lo, coil_hi)) => {
                Self::blended_bracket_coil(
                    coil_lo,
                    coil_hi.as_ref(),
                    point.eval_speed_frac,
                    point.discrete_stage_blend.as_ref(),
                )
                .shr
            }
            None => match self.steady_full_on_stage_coils(
                point.coil_entering_db_c,
                zone.humidity_ratio,
                env.weather.pressure_kpa,
                point.speed_index,
                point.eval_speed_frac,
                &point.cap_eval,
            ) {
                Ok((coil_lo, coil_hi)) => {
                    Self::blended_bracket_coil(
                        &coil_lo,
                        coil_hi.as_ref(),
                        point.eval_speed_frac,
                        point.discrete_stage_blend.as_ref(),
                    )
                    .shr
                }
                Err(_) => return false,
            },
        }
        .clamp(0.0, 1.0);
        let startup_multiplier = self.preview_startup_multiplier(dt_min);
        let staged_capacity_w = point.steady_capacity_w * startup_multiplier;
        let capacity_ceiling = point.steady_capacity_w * self.hvac.control.max_capacity_fraction;
        let ideal_ceiling = point.ideal_max_capacity_w * self.hvac.control.max_capacity_fraction;
        let total_pre_econ = if point.is_ideal_variable_speed {
            point
                .selected_ideal_total_before_startup_w
                .unwrap_or(0.0)
                .clamp(0.0, ideal_ceiling)
                * startup_multiplier
        } else if point.is_ideal_discrete {
            (point.steady_capacity_w * point.plr).clamp(0.0, ideal_ceiling) * startup_multiplier
        } else {
            (staged_capacity_w * point.plr)
                .max(0.0)
                .min(capacity_ceiling)
        };
        let (economizer_full_w, oa_fan_full_w) =
            self.ideal_full_on_economizer_terms(zone, env, point.damper_position_fraction);
        let economizer_effective_w = economizer_full_w * point.plr;
        let coil_capacity = (total_pre_econ - economizer_effective_w).max(0.0);
        let econ_applied = total_pre_econ - coil_capacity;
        let full_on_blower_w = match &point.discrete_stage_blend {
            Some(blend) => blend.fan_power_w,
            None => point
                .ideal_blower_fan_power_w
                .unwrap_or_else(|| self.hvac.fan_power_w(point.flow_m3_s_for_fan)),
        };
        let fan_average_w = (full_on_blower_w + oa_fan_full_w) * point.plr;
        let on_cycle_capacity_pre_econ =
            if (point.is_ideal_variable_speed || point.is_ideal_discrete) && point.plr >= 1.0 {
                total_pre_econ
            } else if point.is_ideal_variable_speed || point.is_ideal_discrete {
                staged_capacity_w.min(startup_multiplier * ideal_ceiling)
            } else {
                staged_capacity_w.min(capacity_ceiling)
            };
        let coil_on = (on_cycle_capacity_pre_econ - economizer_full_w).max(0.0);
        let econ_applied_on = on_cycle_capacity_pre_econ - coil_on;
        let plf = if point.discrete_stage_blend.is_some() {
            1.0
        } else {
            self.hvac.part_load_factor_at(point.plr, point.speed_index)
        };
        let base_runtime_fraction = if plf > 0.0 {
            (point.plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let eir_ratio = if plf > 0.0 {
            point.eir_ratio_base / plf
        } else {
            point.eir_ratio_base
        };
        let compressor_w = match &point.discrete_stage_blend {
            Some(blend) => (coil_capacity * blend.effective_eir).max(0.0),
            None => (coil_capacity * point.stage_eir * eir_ratio).max(0.0),
        };
        let effective_load = (self.ctrl_duty_cycle
            * self.ctrl_load_fraction
            * self.dr_load_fraction
            * self.dr_duty_cycle)
            .clamp(0.0, 1.0);
        let total_electric_w = compressor_w + fan_average_w;
        let thermal_ratio =
            if self.ctrl_power_limit_w.is_finite() && total_electric_w > self.ctrl_power_limit_w {
                self.ctrl_power_limit_w / total_electric_w.max(f64::MIN_POSITIVE)
            } else {
                1.0
            };
        let fan_multiplier = super::reactive::secondary_motor_real_multiplier(
            &super::reactive::FAN_MOTOR_ZIP,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let served_coil_econ_w = availability
            .served((shr * coil_capacity + econ_applied) * effective_load * thermal_ratio);
        let served_fan_w =
            availability.served(fan_average_w * effective_load * thermal_ratio * fan_multiplier);
        let airstream_sensible_w = -served_coil_econ_w + served_fan_w;
        let airstream_latent_w =
            availability.served(-(1.0 - shr) * coil_capacity * effective_load * thermal_ratio);
        let on_cycle_sensible_w = -(shr * coil_on + econ_applied_on)
            + (full_on_blower_w + oa_fan_full_w) * fan_multiplier;
        let runtime_fraction =
            (base_runtime_fraction * effective_load * thermal_ratio * availability.fraction())
                .clamp(0.0, 1.0);
        let flow_m3_s = self.selected_stage_flow_m3_s(point.speed_index, point.eval_speed_frac);
        let resolution = match self.hvac.resolve_dynamic_duct_at_flow(env, flow_m3_s) {
            Ok(resolution) => resolution,
            Err(_) => return false,
        };
        match resolution {
            super::duct_distribution::DynamicDuctResolution::StaticFallback {
                served_fraction,
                ..
            } => served_fraction > 0.0 && airstream_sensible_w < 0.0,
            super::duct_distribution::DynamicDuctResolution::Dynamic {
                stage,
                conditions,
                context,
            } => {
                let operation = hares_physics::duct_model::DuctOperation {
                    part_load_ratio: point.plr,
                    runtime_fraction,
                    airstream_sensible_w,
                    airstream_latent_w,
                    on_cycle_sensible_w,
                };
                stage
                    .forward(&conditions, Some(&context), &operation)
                    .is_ok_and(|forward| {
                        !super::duct_distribution::dynamic_cooling_delivery_holds_off(
                            forward.served_sensible_w,
                            forward.served_latent_w,
                        )
                    })
            }
        }
    }

    /// Whether the current solver request authoritatively suppresses all
    /// cooling work: an arrived zero/wrong-sign request, or a cooling-sign
    /// request whose DSE inversion fails closed to zero.
    fn ideal_request_holds_off(&self) -> bool {
        self.use_ideal
            && ((self.ideal_capacity_signal_arrived && self.ideal_capacity_w >= -f64::EPSILON)
                || (self.ideal_capacity_w < -f64::EPSILON
                    && self.hvac.pre_dse_capacity_w(self.ideal_capacity_w) >= -f64::EPSILON))
    }

    fn refresh_ideal_capacity_staging(&mut self, _env: &EnvironmentState) {
        // A unit declared to serve none of its axis load stays in `Standby`:
        // the sequential leg's request (zero or non-zero) must never re-arm
        // it. `update_control` already committed `Standby`; preserve it.
        if self.hvac.config.space_fraction <= 0.0 {
            self.hvac.control_forced_off = true;
            self.rest_staging();
            if self.operating_mode != OperatingMode::Off {
                self.operating_mode = OperatingMode::Standby;
            }
            return;
        }
        if matches!(self.ctrl_mode_override, Some(OperatingMode::Off))
            || self.dr_load_fraction <= 0.0
        {
            self.hvac.control_forced_off = true;
            self.rest_staging();
            self.operating_mode = OperatingMode::Off;
            return;
        }
        if !self.use_ideal {
            return;
        }
        if self.ideal_request_holds_off() {
            self.rest_staging();
            self.operating_mode = OperatingMode::Off;
        }
    }

    /// Hold the coil off at the current step's staging: zero the selected
    /// speed and duty cycle, and rest the economizer damper at its IAQ
    /// minimum so an off step reports the resting position.
    fn rest_staging(&mut self) {
        self.hvac.runtime.last_speed_index = 0;
        self.hvac.runtime.last_speed_frac = 0.0;
        self.hvac.runtime.duty_cycle = 0.0;
        self.damper_position_fraction = self
            .economizer
            .as_ref()
            .map_or(0.0, |econ| econ.minimum_position_fraction);
    }

    fn apply_dr_level(&mut self, level: DRLevel) {
        self.dr_level = level;
        match level {
            DRLevel::Normal => {
                self.dr_setpoint_offset_c = 0.0;
                self.dr_duty_cycle = 1.0;
                self.dr_load_fraction = 1.0;
            }
            DRLevel::Moderate => {
                // Raise cooling setpoint by 1°C → less cooling demand.
                self.dr_setpoint_offset_c = 1.0;
                self.dr_duty_cycle = 1.0;
                self.dr_load_fraction = 1.0;
            }
            DRLevel::High => {
                self.dr_setpoint_offset_c = 2.0;
                self.dr_duty_cycle = 1.0;
                self.dr_load_fraction = 0.8;
            }
            DRLevel::Critical => {
                self.dr_setpoint_offset_c = 3.0;
                self.dr_duty_cycle = 1.0;
                self.dr_load_fraction = 0.5;
            }
            DRLevel::GridEmergency => {
                self.dr_setpoint_offset_c = 0.0;
                self.dr_duty_cycle = 1.0;
                self.dr_load_fraction = 0.0;
            }
        }
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Air Conditioner",
        Box::new(|config| Box::new(AirConditioner::new(config))),
    );
    registry.register("Room AC", Box::new(|config| Box::new(RoomAC::new(config))));
}

#[cfg(test)]
fn typed_ac_test_config(eir: f64) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "AC".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 8_000.0,
            eir,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                cooling_setpoint_c: Some(24.0),
                heating_setpoint_c: Some(18.0),
                heating_setpoint_source: None,
                cooling_setpoint_source: None,
                ..HvacSetpointConfig::default()
            },
            hysteresis_c: Some(1.0),
            airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: crate::DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, ControlSignal, DRLevel, EnvironmentState, ExecutionStage, GridState,
        HaresError, HumidityAccumulator, HvacControllerSnapshot, HvacControllerUpdate,
        OperatingMode, PortSlots, ScheduleSource, ThermalAccumulator, ThermalCategory,
        WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::{
        AC_CHECKPOINT_VERSION, AirConditioner, AirConditionerState, CoolingCore, HvacEquipmentType,
        RoomAC, SpeedControlMode,
    };
    use crate::hvac::RuntimeSetpointOverride;
    use crate::hvac::ThermostatMode;
    use crate::hvac::cooling_conservation::{
        assert_cooling_delivers_full_nameplate, sample_cooling_step,
    };
    use crate::{load_versioned, try_save_versioned};

    use crate::{
        CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig, EquipmentRegistry,
        HvacSetpointConfig, RoomAcConfig,
    };
    use hares_physics::constants::BTU_PER_HR_PER_W;

    fn env(
        zone_temp_c: f64,
        humidity_ratio: f64,
        _wet_bulb_c: f64,
        outdoor_c: f64,
    ) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_c,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn ac_config() -> EquipmentConfig {
        super::typed_ac_test_config(0.33)
    }

    /// One cooling stage's full-on operating data derived independently from
    /// the configured stage table, curve coefficients, and fan law rather
    /// than from the ideal staging helper under test.
    #[derive(Clone, Copy, Debug)]
    pub(super) struct IndependentStage {
        pub(super) capacity_w: f64,
        pub(super) shr: f64,
        pub(super) blower_fan_w: f64,
    }

    /// Signed net-sensible delivery formula, written independently of the
    /// production ideal cooling module.
    pub(super) fn independent_delivery_w(
        total_capacity_w: f64,
        shr: f64,
        economizer_credit_w: f64,
        fan_heat_w: f64,
    ) -> f64 {
        let total = total_capacity_w.max(0.0);
        let shr = shr.clamp(0.0, 1.0);
        let credit = economizer_credit_w.max(0.0);
        shr * (total - credit).max(0.0) + total.min(credit) - fan_heat_w
    }

    /// Evaluate every configured cooling stage's full-on capacity, coil SHR,
    /// and cubic blower power from the configured tables and physics.
    pub(super) fn independent_ideal_stages(
        env: &EnvironmentState,
        core: &CoolingCore,
    ) -> Vec<IndependentStage> {
        use hares_physics::{
            air_properties::moist_air_density_kg_m3,
            biquadratic::biquadratic,
            psychrometrics::{SPECIFIC_HEAT_DRY_AIR_KJ_KG_K, wet_bulb_from_humidity_ratio},
        };
        let zone = &env.zones[0];
        let rho = moist_air_density_kg_m3(
            env.weather.pressure_kpa * 1000.0,
            zone.temperature_c,
            zone.humidity_ratio.max(0.0),
        );
        let source_temp_c = env.weather.outdoor_temp_c;
        core.hvac
            .config
            .cooling_capacities_w
            .iter()
            .enumerate()
            .map(|(index, &nominal_capacity_w)| {
                let flow_m3_s = core.hvac.airflow_m3_s_for_capacity_w(nominal_capacity_w);
                let blower_fan_w = core.hvac.fan_power_w(flow_m3_s);
                let entering_db_c = if flow_m3_s > 0.0 {
                    let mfr = flow_m3_s * rho;
                    if mfr > 0.0 {
                        zone.temperature_c
                            + blower_fan_w / (mfr * SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * 1000.0)
                    } else {
                        zone.temperature_c
                    }
                } else {
                    zone.temperature_c
                };
                let entering_wb_c = wet_bulb_from_humidity_ratio(
                    entering_db_c,
                    zone.humidity_ratio.max(0.0),
                    env.weather.pressure_kpa * 1000.0,
                );
                let capacity_coeffs = core
                    .hvac
                    .config
                    .biquadratic_coeffs
                    .get(index * 2)
                    .copied()
                    .unwrap_or([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
                let raw = biquadratic(&capacity_coeffs, entering_wb_c, source_temp_c).max(0.0);
                let ff_coeffs = if core.hvac.config.cap_ff_coeffs.len() == 1 {
                    core.hvac.config.cap_ff_coeffs[0]
                } else {
                    core.hvac
                        .config
                        .cap_ff_coeffs
                        .get(index)
                        .copied()
                        .unwrap_or([1.0, 0.0, 0.0])
                };
                let ff = core.flow_fraction_correction;
                let flow_ratio = ff_coeffs[0] + ff_coeffs[1] * ff + ff_coeffs[2] * ff * ff;
                let capacity_w = (nominal_capacity_w * raw * flow_ratio).max(0.0);
                let ao = if core.coil_ao_by_stage.is_empty() {
                    10.0
                } else {
                    core.coil_ao_by_stage[index.min(core.coil_ao_by_stage.len() - 1)]
                };
                let shr = super::calculate_shr(
                    entering_db_c,
                    zone.humidity_ratio,
                    env.weather.pressure_kpa,
                    capacity_w,
                    flow_m3_s,
                    ao,
                )
                .expect("independent stage coil solve succeeds")
                .shr
                .clamp(0.0, 1.0);
                IndependentStage {
                    capacity_w,
                    shr,
                    blower_fan_w,
                }
            })
            .collect()
    }

    /// Full-on economizer credit and outdoor-air fan power derived from the
    /// configured damper flow and outdoor conditions.
    pub(super) fn independent_economizer_terms(
        env: &EnvironmentState,
        core: &CoolingCore,
        damper_position_fraction: f64,
    ) -> (f64, f64) {
        let Some(economizer) = core.economizer.as_ref() else {
            return (0.0, 0.0);
        };
        let oa_flow_m3_s = damper_position_fraction * economizer.damper.design_oa_flow_m3_s;
        if oa_flow_m3_s <= 0.0 {
            return (0.0, 0.0);
        }
        let zone = &env.zones[0];
        let rho = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            env.weather.outdoor_temp_c,
            env.weather.outdoor_humidity_ratio,
        );
        let credit_w = (rho
            * oa_flow_m3_s
            * hares_physics::constants::CP_DRY_AIR_J_KG_K
            * (zone.temperature_c - env.weather.outdoor_temp_c))
            .max(0.0);
        let oa_fan_w = oa_flow_m3_s * core.hvac.config.fan_power_w_per_m3_s;
        (credit_w, oa_fan_w)
    }

    /// Solve `N(f) = request_w` on a variable-speed bracket with no fan heat,
    /// economizer, startup ramp, or capacity cap, where
    /// `N(f) = shr(f) * capacity(f)`.
    pub(super) fn independent_unfanned_variable_root(
        low: IndependentStage,
        high: IndependentStage,
        request_w: f64,
    ) -> Option<f64> {
        let c0 = low.capacity_w;
        let c1 = high.capacity_w - low.capacity_w;
        let s0 = low.shr;
        let s1 = high.shr - low.shr;
        let a = s1 * c1;
        let b = s0 * c1 + s1 * c0;
        let c = s0 * c0 - request_w;
        if a.abs() < 1e-18 {
            if b.abs() < 1e-18 {
                return None;
            }
            let f = -c / b;
            return (0.0..=1.0).contains(&f).then_some(f);
        }
        let discriminant = b * b - 4.0 * a * c;
        if discriminant < 0.0 {
            return None;
        }
        let sq = libm::sqrt(discriminant);
        let q = -0.5 * (b + if b >= 0.0 { sq } else { -sq });
        let mut roots = [q / a, c / q];
        roots.sort_by(f64::total_cmp);
        roots
            .into_iter()
            .find(|f| *f >= -1e-12 && *f <= 1.0 + 1e-12)
            .map(|f| f.clamp(0.0, 1.0))
    }

    fn room_ac_config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "AC".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 10.0,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W),
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                shr: None,
                startup_cd: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap()
    }

    fn ac_config_with(mutator: impl FnOnce(&mut CentralAirConditionerConfig)) -> EquipmentConfig {
        let mut typed = ac_config().typed::<CentralAirConditionerConfig>().unwrap();
        mutator(&mut typed);
        EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed).unwrap()
    }

    fn variable_speed_ashp_cooling_config() -> EquipmentConfig {
        ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.25; 4]);
            typed.stage_shrs = Some(vec![0.75; 4]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.capacity_biquadratic_coeffs = Some(
                "[[1.713985197,-0.074616772,0.002974689,0.005776335,-0.000103131,-0.000668885],\
                  [1.15285674,-0.024537305,0.001766652,0.005860301,-0.00007724,-0.000664725],\
                  [0.646199212,0.021351323,0.000659103,0.006938086,-0.00006738,-0.000688108],\
                  [0.917789168,-0.006032257,0.001363272,0.005325741,-0.00005658,-0.000638578]]"
                    .to_string(),
            );
            typed.eir_biquadratic_coeffs = Some(
                "[[-0.045923862,0.068290907,-0.002190334,-0.01723332,0.001038721,-0.000199632],\
                  [1.704609139,-0.104882204,0.002182137,-0.016728513,0.000954018,-0.000126467],\
                  [-0.006254016,0.04633196,-0.001423491,0.011872571,0.000481095,-0.000516952],\
                  [-0.518432777,0.099278762,-0.002760483,0.013988232,0.000435194,-0.000557202]]"
                    .to_string(),
            );
        })
    }

    fn ashp_curve_capacities_w(cfg: &EquipmentConfig, environment: &EnvironmentState) -> Vec<f64> {
        let typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
        let cap_curves: Vec<[f64; 6]> = serde_json::from_str(
            typed
                .capacity_biquadratic_coeffs
                .as_deref()
                .expect("shipped capacity curves"),
        )
        .unwrap();
        let zone = &environment.zones[0];
        let entering_wb_c = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
            zone.temperature_c,
            zone.humidity_ratio,
            environment.weather.pressure_pa(),
        );
        typed
            .stage_capacities_w
            .as_deref()
            .expect("stage capacities")
            .iter()
            .zip(&cap_curves)
            .map(|(&rated_w, coeffs)| {
                rated_w
                    * hares_physics::biquadratic::biquadratic(
                        coeffs,
                        entering_wb_c,
                        environment.weather.outdoor_temp_c,
                    )
                    .max(0.0)
            })
            .collect()
    }

    fn room_ac_config_with(mutator: impl FnOnce(&mut RoomAcConfig)) -> EquipmentConfig {
        let mut typed = room_ac_config().typed::<RoomAcConfig>().unwrap();
        mutator(&mut typed);
        EquipmentConfig::from_typed("AC".to_string(), "Room AC".to_string(), typed).unwrap()
    }

    fn env_at_second(zone_temp_c: f64, outdoor_c: f64, second: i64) -> EnvironmentState {
        let mut e = env(zone_temp_c, 0.008, 20.0, outdoor_c);
        e.current_time += ChronoDuration::seconds(second);
        e
    }

    #[test]
    fn dr_forced_off_resumes_thermostat_control_at_event_end() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // Zone above the cooling band: the thermostat calls for cooling.
        let env = env_at_second(27.0, 35.0, 0);
        eq.init(&cfg, &env).unwrap();

        // Before the event the thermostat calls for cooling and delivers.
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.electrical.net_active_w() > 0.0,
            "the thermostat call must deliver before the event"
        );

        // A DR event's TurnOff forces Off through ModeOverride. The forced
        // mode is sticky by design and must hold through every step of the
        // event.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        for second in [60, 120, 180] {
            let event_env = env_at_second(27.0, 35.0, second);
            assert_eq!(eq.update_control(&event_env), OperatingMode::Off);
            ports.zero();
            eq.step(&event_env, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(
                ports.electrical.net_active_w(),
                0.0,
                "the forced-off override must hold through every event step"
            );
        }

        // The event's end dispatches the mode release. The step after the
        // last event step must deliver per the thermostat again.
        eq.apply_control(&ControlSignal::mode_release()).unwrap();
        let after_env = env_at_second(27.0, 35.0, 240);
        assert_eq!(
            eq.update_control(&after_env),
            OperatingMode::Cooling,
            "the release must hand the unit back to its own thermostat"
        );
        ports.zero();
        eq.step(&after_env, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            ports.electrical.net_active_w() > 0.0,
            "the step after the last event step must deliver per the thermostat again"
        );
    }

    #[test]
    fn mode_override_and_cleared_state_survive_checkpoint_round_trip() {
        let cfg = ac_config();
        let env = env_at_second(20.0, 35.0, 0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();

        let state = eq.save_state().unwrap();
        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.core.ctrl_mode_override,
            Some(OperatingMode::Cooling),
            "the forced mode must survive the checkpoint round trip"
        );

        restored
            .apply_control(&ControlSignal::mode_release())
            .unwrap();
        let cleared_state = restored.save_state().unwrap();
        let mut cleared = AirConditioner::new(cfg.clone());
        cleared.init(&cfg, &env).unwrap();
        cleared.load_state(&cleared_state).unwrap();
        assert_eq!(
            cleared.core.ctrl_mode_override, None,
            "the cleared override must survive the checkpoint round trip"
        );
        assert_eq!(
            cleared.update_control(&env),
            OperatingMode::Off,
            "after the cleared round trip the thermostat controls again"
        );
    }

    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        use hares_types::ControlSignal;

        // The arm stores every numeric field raw — DutyCycle on_fraction,
        // LoadFraction, PowerLimit, MaxCapacityFraction, deadband (into
        // hysteresis), IdealCapacity — while the water-heater arms reject
        // the same DutyCycle domain and the central validator rejects all
        // of these on the checked path. Negative IdealCapacity is
        // legitimate here (cooling), so the checked values are non-finite only.
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = env(24.0, 0.01, 18.0, 30.0);
        eq.init(&cfg, &e).unwrap();

        for (bad, token) in [
            (
                ControlSignal::DutyCycle {
                    on_fraction: 1.5,
                    period_s: None,
                    component: None,
                },
                "duty",
            ),
            (ControlSignal::LoadFraction { fraction: 5.0 }, "fraction"),
            (
                ControlSignal::PowerLimit {
                    max_power_w: -5.0,
                    ramp_rate_w_per_s: None,
                },
                "power",
            ),
            (
                ControlSignal::MaxCapacityFraction { fraction: 5.0 },
                "capacity",
            ),
            (
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: None,
                    cooling_setpoint_c: Some(5000.0),
                    deadband_c: Some(100.0),
                },
                "setpoint",
            ),
            (
                ControlSignal::IdealCapacity {
                    capacity_w: f64::NAN,
                    degraded: false,
                },
                "capacity",
            ),
        ] {
            let err = eq
                .apply_control_unchecked(&bad)
                .expect_err("out-of-domain control value must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains(token),
                "error must name the offending signal for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn air_conditioner_descriptor_contracts() {
        let cfg = ac_config();
        let eq = AirConditioner::new(cfg);
        assert_eq!(eq.descriptor().stage, ExecutionStage::Thermal);
        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::THERMAL_SETPOINT)
        );

        let telemetry_names: Vec<_> = eq
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|field| field.name.as_ref())
            .collect();
        assert!(telemetry_names.contains(&tk::ELECTRIC_KW));
        assert!(telemetry_names.contains(&tk::SENSIBLE_COOLING_W));
        assert!(telemetry_names.contains(&tk::LATENT_COOLING_W));
        assert!(telemetry_names.contains(&tk::SHR));
        assert!(telemetry_names.contains(&tk::OPERATING_MODE));
    }

    #[test]
    fn air_conditioner_classes_forward_duct_step_context_to_the_hvac_core() {
        let ctx = hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.02,
            mechanical_supply_m3_s: 0.03,
            mechanical_exhaust_m3_s: 0.0,
            mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Supply,
        };
        let mut ac = AirConditioner::new(ac_config());
        ac.set_duct_step_context(ctx);
        assert_eq!(ac.core.hvac.duct_step_context, ctx);

        let mut room = RoomAC::new(room_ac_config());
        room.set_duct_step_context(ctx);
        assert_eq!(room.core.hvac.duct_step_context, ctx);
    }

    #[test]
    fn room_ac_forces_single_speed_and_duct_dse_one() {
        let cfg = room_ac_config();
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &env(26.0, 0.009, 18.0, 30.0)).unwrap();
        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            super::SpeedControlMode::SingleSpeed
        );
        assert_eq!(eq.core.hvac.config.duct_dse, 1.0);
    }

    #[test]
    fn room_ac_init_uses_explicit_startup_cd() {
        // Explicit startup_cd sets startup.c_d only, NOT plf_cooling_degradation_coeff.
        // PLF Cd is derived from SEER (0.20 for SEER < 13), decoupled from startup ramp.
        let explicit_cd = 0.15;
        let cfg = EquipmentConfig::from_typed(
            "room_ac_explicit".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: BTU_PER_HR_PER_W / 10.0,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                startup_cd: Some(explicit_cd),
                ..room_ac_defaults()
            },
        )
        .unwrap();
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &env(26.0, 0.009, 18.0, 30.0)).unwrap();
        // SEER = 10 → SEER < 13 → PLF Cd = 0.20 (from derived_plf_cd, NOT from explicit_cd).
        assert!((eq.core.hvac.runtime.plf_cooling_degradation_coeff - 0.20).abs() < 1e-9);
        assert!((eq.core.hvac.runtime.startup.c_d - explicit_cd).abs() < 1e-9);
    }

    #[test]
    fn room_ac_init_honours_an_explicit_plf_cd() {
        // An explicit plf_cd (an ISO 16358-1 CSPF unit) overrides the
        // SEER-derived cycling coefficient while leaving the startup ramp at
        // its default. SEER 16 would otherwise derive 0.07.
        let cfg = EquipmentConfig::from_typed(
            "room_ac_iso_cspf".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                plf_cd: Some(0.25),
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: BTU_PER_HR_PER_W / 16.0,
                ..room_ac_defaults()
            },
        )
        .unwrap();
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &env(26.0, 0.009, 18.0, 30.0)).unwrap();
        assert!((eq.core.hvac.runtime.plf_cooling_degradation_coeff - 0.25).abs() < 1e-9);
        assert!(
            eq.core.hvac.runtime.startup.c_d.abs() < 1e-9,
            "an explicit plf_cd must not touch the startup ramp, got {}",
            eq.core.hvac.runtime.startup.c_d
        );
    }

    #[test]
    fn room_ac_init_uses_derived_cd_when_no_explicit() {
        // No explicit startup_cd → derived from SEER. SEER < 13 → PLF Cd = 0.20.
        // startup.c_d remains at DEFAULT_STARTUP_CD (0.0) — startup ramp is opt-in.
        let eir = BTU_PER_HR_PER_W / 10.0;
        let cfg = EquipmentConfig::from_typed(
            "room_ac_derived".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                startup_cd: None,
                ..room_ac_defaults()
            },
        )
        .unwrap();
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &env(26.0, 0.009, 18.0, 30.0)).unwrap();
        assert!((eq.core.hvac.runtime.plf_cooling_degradation_coeff - 0.20).abs() < 1e-9);
        assert!(
            eq.core.hvac.runtime.startup.c_d.abs() < 1e-9,
            "startup.c_d must be 0.0 (DEFAULT_STARTUP_CD) when no explicit startup_cd provided, got {}",
            eq.core.hvac.runtime.startup.c_d
        );
    }

    #[test]
    fn room_ac_init_uses_static_fallback_when_no_derived() {
        // EIR is zero → derived_cooling_startup_cd returns None → fallback 0.20.
        // However, validation will reject zero EIR before Cd init is reached.
        let cfg = EquipmentConfig::from_typed(
            "room_ac_fallback".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 0.0,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                startup_cd: None,
                ..room_ac_defaults()
            },
        )
        .unwrap();
        let mut eq = RoomAC::new(cfg.clone());
        assert!(
            eq.init(&cfg, &env(26.0, 0.009, 18.0, 30.0)).is_err(),
            "zero eir should fail validation before reaching Cd init"
        );
    }

    fn room_ac_defaults() -> RoomAcConfig {
        RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 0.0,
            eir: 0.0,
            setpoint: HvacSetpointConfig {
                cooling_setpoint_c: None,
                heating_setpoint_c: None,
                heating_setpoint_source: None,
                cooling_setpoint_source: None,
                ..HvacSetpointConfig::default()
            },
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        }
    }

    /// Regression: AC step() previously called update_control() internally,
    /// causing the thermostat FSM to advance twice per timestep.
    /// step() must be pure physics: calling it without a prior update_control()
    /// must leave the equipment in its initial Off state.
    #[test]
    fn step_does_not_call_update_control_internally() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // Zone well above setpoint (28°C vs 24°C setpoint); an internal
        // update_control() would switch to Cooling mode and draw power.
        let environment = env(28.0, 0.01, 19.0, 35.0);
        eq.init(&cfg, &environment).unwrap();
        // Deliberately skip update_control() before step().
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(
            eq.telemetry().get(tk::OPERATING_MODE),
            Some(0.0),
            "step() must not change operating mode; it must remain Off when \
             update_control() was never called",
        );
        assert_eq!(
            eq.telemetry().get(tk::ELECTRIC_KW),
            Some(0.0),
            "no power should be drawn when operating mode is Off",
        );
    }

    /// A cooling unit serving none of the load (`fraction_load_served = 0`,
    /// a heating-only heat pump's dormant cooling side) delivers nothing on
    /// a cooling call: the declared fraction holds the step in Standby, so no
    /// cooling is delivered without a draw. The core output must satisfy the
    /// contract.
    #[test]
    fn zero_fraction_cooling_step_delivers_nothing_and_resolves_to_standby() {
        let cfg = ac_config_with(|typed| typed.fraction_load_served = Some(0.0));
        let mut eq = AirConditioner::new(cfg.clone());
        let hot = env(26.0, 0.01, 19.0, 30.0);
        eq.init(&cfg, &hot).unwrap();
        assert_eq!(eq.update_control(&hot), OperatingMode::Standby);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&hot, Duration::from_secs(60), &mut ports).unwrap();

        // No served load: zero thermal, humidity and electrical flow.
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(ports.thermal[0].latent_gain_w, 0.0);
        assert_eq!(ports.humidity[0].moisture_mass_flow_kg_s, 0.0);
        assert_eq!(ports.electrical.load_power_w, 0.0);
        // Intensive surfaces: COP undefined, SHR unregistered.
        assert_eq!(eq.telemetry().get(tk::COP), Some(0.0));
        assert!(
            !eq.telemetry().contains_key(tk::SHR),
            "SHR must stay unregistered when no sensible cooling is served"
        );
        let co = eq.core_output();
        assert_eq!(
            co.state.operating_mode,
            Some(OperatingMode::Standby),
            "a zero-fraction cooling call delivers nothing and resolves to Standby"
        );
        assert_eq!(co.performance.cop, None);
        assert_eq!(co.flows.thermal_output_w, Some(0.0));
        hares_types::validate_core_contract(eq.descriptor(), co, &mut Vec::new())
            .expect("zero-fraction cooling step must satisfy the core-output contract");
    }

    /// The declared load fraction no longer scales the served surface: a
    /// room AC at 0.5 delivers the same extensive output as at 1.0 (up to
    /// 100 percent of the nameplate), so the served cooling matches the
    /// served meter (First-Law conservation), and the intensive COP is
    /// unchanged.
    #[test]
    fn room_ac_delivers_full_nameplate_at_partial_fraction() {
        let hot = env(28.0, 0.01, 19.0, 35.0);

        let run = |fraction: f64| {
            let cfg = room_ac_config_with(|typed| typed.fraction_load_served = Some(fraction));
            let mut eq = RoomAC::new(cfg.clone());
            eq.init(&cfg, &hot).unwrap();
            assert_eq!(eq.update_control(&hot), OperatingMode::Cooling);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&hot, Duration::from_secs(60), &mut ports).unwrap();
            (
                ports.electrical.net_active_w(),
                ports.thermal[0].sensible_gain_w,
                ports.thermal[0].latent_gain_w,
                ports.humidity[0].moisture_mass_flow_kg_s,
                eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0),
                eq.telemetry().get(tk::COP),
            )
        };

        let (electric_full, sensible_full, latent_full, humidity_full, compressor_full, cop_full) =
            run(1.0);
        let (electric_half, sensible_half, latent_half, humidity_half, compressor_half, cop_half) =
            run(0.5);

        assert!(
            sensible_full < -1.0 && latent_full < -1.0,
            "the room AC at fraction 1.0 must deliver sensible and latent cooling, \
             got sensible={sensible_full:.1} W, latent={latent_full:.1} W"
        );
        assert!(compressor_full > 0.0, "the compressor sub-meter is active");
        for (name, full, half) in [
            ("meter", electric_full, electric_half),
            ("compressor sub-meter", compressor_full, compressor_half),
            ("sensible zone delivery", sensible_full, sensible_half),
            ("latent zone delivery", latent_full, latent_half),
            ("humidity port", humidity_full, humidity_half),
        ] {
            assert!(
                (half - full).abs() < 1e-6,
                "load fraction 0.5 must not scale the room AC {name}: \
                 full={full}, half={half}"
            );
        }
        let cop_full = cop_full.expect("COP registered while cooling");
        let cop_half = cop_half.expect("COP registered while cooling");
        assert!(
            (cop_full - cop_half).abs() < 1e-9,
            "COP must stay invariant under space_fraction: full={cop_full}, half={cop_half}"
        );
    }

    fn central_ac_at(sf: f64) -> EquipmentConfig {
        let mut cfg = ac_config_with(|typed| typed.fraction_load_served = Some(sf));
        cfg.zone_capacitance_j_per_k = 7_200_000.0;
        cfg
    }

    fn room_ac_at(sf: f64) -> EquipmentConfig {
        let mut cfg = room_ac_config_with(|typed| typed.fraction_load_served = Some(sf));
        cfg.zone_capacitance_j_per_k = 7_200_000.0;
        cfg
    }

    /// A ducted central AC with a distinct duct zone (2) and a basement
    /// share (zone 3), so the sweep exercises the duct-zone DuctLoss and the
    /// basement split as served extensive surfaces.
    fn ducted_ac_at(sf: f64) -> EquipmentConfig {
        let mut cfg = ac_config_with(|typed| {
            typed.fraction_load_served = Some(sf);
            typed.duct = DuctConfig {
                dse_cool: Some(0.8),
                duct_zone_id: Some(2),
                ..DuctConfig::default()
            };
        });
        cfg.test_extras_mut()
            .insert("basement_zone_id".to_string(), 3.0.into());
        cfg.test_extras_mut()
            .insert("basement_airflow_ratio".to_string(), 0.2.into());
        cfg.zone_capacitance_j_per_k = 7_200_000.0;
        cfg
    }

    /// A positive declared fraction delivers the full nameplate on every
    /// extensive surface a cooling step writes, and the intensive COP stays
    /// invariant. The sweep covers the central AC and the room AC, including a
    /// ducted unit whose duct-zone DuctLoss and basement share are served
    /// surfaces too; the heat-pump coolers carry their own sweep in
    /// `heat_pump::cooler`.
    #[test]
    fn cooling_served_extensives_ignore_space_fraction() {
        type Fixture = (
            &'static str,
            &'static str,
            fn(f64) -> EquipmentConfig,
            &'static [&'static str],
        );
        let registry = EquipmentRegistry::new();
        let environment = env(28.0, 0.010, 19.0, 35.0);
        let fixtures: [Fixture; 3] = [
            (
                "central AC",
                "Air Conditioner",
                central_ac_at,
                &["FAN_KW", "FAN_HEAT_W"],
            ),
            ("room AC", "Room AC", room_ac_at, &[]),
            (
                "ducted central AC",
                "Air Conditioner",
                ducted_ac_at,
                &["DUCT_LOSS_W", "FAN_KW", "FAN_HEAT_W"],
            ),
        ];
        for (label, class, config_for, must_be_nonzero) in fixtures {
            let reference_cfg = config_for(1.0);
            let mut reference_eq = registry.create(class, reference_cfg.clone()).unwrap();
            reference_eq.init(&reference_cfg, &environment).unwrap();
            let reference = sample_cooling_step(reference_eq.as_mut(), &environment);
            for ch in must_be_nonzero {
                assert!(
                    crate::hvac::cooling_conservation::channel(&reference, ch).abs() > 1e-6,
                    "{label}: the full-fraction reference must exercise {ch} \
                     so its invariance is not vacuous"
                );
            }
            for sf in [0.0, 0.2, 0.4, 0.6] {
                let cfg = config_for(sf);
                let mut eq = registry.create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &environment).unwrap();
                let sample = sample_cooling_step(eq.as_mut(), &environment);
                assert_cooling_delivers_full_nameplate(&reference, &sample, sf, label);
            }
        }
    }

    /// Off-nominal bus voltage: the compressor and fan thermal-port
    /// contributions carry the voltage-scaled draw, so the HVAC cooling port
    /// total matches `CoreOutput.flows.thermal_output_w` (the check
    /// `verify_equipment_thermal_consistency` makes on the dwelling). The
    /// reported nominal draw stays the pre-voltage reference sum, unchanged
    /// by the bus voltage.
    #[test]
    fn cooling_thermal_port_matches_core_output_under_off_nominal_bus_voltage() {
        let cfg = ac_config();
        let run = |voltage_pu: f64| {
            let mut environment = env(28.0, 0.009, 19.0, 35.0);
            environment.grid.voltage_pu = voltage_pu;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            let port_total: f64 = ports
                .thermal
                .iter()
                .map(|t| {
                    t.sensible_for_category(ThermalCategory::HvacCooling)
                        + t.radiant_for_category(ThermalCategory::HvacCooling)
                        + t.latent_for_category(ThermalCategory::HvacCooling)
                })
                .sum();
            (
                port_total,
                eq.core_output().flows.thermal_output_w.unwrap(),
                eq.telemetry().get(tk::ELECTRIC_KW).unwrap(),
                eq.nominal_electric_draw_w(),
            )
        };

        let (port_nominal, core_nominal, electric_nominal, nominal_draw_nominal) = run(1.0);
        let (port_sag, core_sag, electric_sag, nominal_draw_sag) = run(0.85);

        for (label, port, core) in [
            ("nominal voltage", port_nominal, core_nominal),
            ("0.85 pu", port_sag, core_sag),
        ] {
            assert!(
                (port - core).abs() <= 1.0_f64.max(1e-6 * port.abs()),
                "{label}: HVAC cooling port total {port} must match \
                 CoreOutput thermal_output_w {core}"
            );
        }
        // The off-nominal multiplier changes the delivered draw ...
        assert!(
            (electric_sag - electric_nominal).abs() > 1e-9,
            "0.85 pu must change the delivered electric draw \
             (nominal={electric_nominal}, sag={electric_sag})"
        );
        // ... while the reported nominal component draw is the pre-voltage
        // reference sum, unchanged by the bus voltage.
        let nominal_draw_nominal =
            nominal_draw_nominal.expect("the cooling step reports a nominal draw");
        let nominal_draw_sag = nominal_draw_sag.expect("the cooling step reports a nominal draw");
        assert!(
            (nominal_draw_nominal - nominal_draw_sag).abs() < 1e-9,
            "nominal component draw must be the pre-voltage sum: \
             nominal={nominal_draw_nominal}, sag={nominal_draw_sag}"
        );
    }

    /// Grid outage (de-energized bus): the compressor/blower have no supply,
    /// so cooling is forced off at the control level — zero draw, zero
    /// delivered cooling. An islanded home (battery/generator backup holding
    /// the bus at nominal) keeps cooling; control resumes on restoration.
    #[test]
    fn grid_outage_forces_cooling_off_and_islanded_home_keeps_cooling() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let env_hot = env(28.0, 0.01, 19.0, 35.0);
        eq.init(&cfg, &env_hot).unwrap();

        // Baseline: zone above setpoint → cooling runs.
        assert_eq!(eq.update_control(&env_hot), OperatingMode::Cooling);

        // Utility outage, no backup: forced off, no draw, no delivered heat.
        let mut env_outage = env(28.0, 0.01, 19.0, 35.0);
        env_outage.grid.voltage_pu = 0.0;
        assert_eq!(eq.update_control(&env_outage), OperatingMode::Off);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            ports.electrical.load_power_w, 0.0,
            "no electric draw during outage"
        );
        assert_eq!(
            ports.thermal[0].sensible_gain_w, 0.0,
            "no delivered cooling during outage"
        );
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(0.0));

        // Islanded: utility out but a backup source holds the bus at nominal
        // → the bus is energized and cooling proceeds normally.
        let mut env_islanded = env(28.0, 0.01, 19.0, 35.0);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        assert_eq!(eq.update_control(&env_islanded), OperatingMode::Cooling);

        // Restoration: thermostat control resumes.
        assert_eq!(eq.update_control(&env_hot), OperatingMode::Cooling);
    }

    /// The crankcase heater is a standby load: a de-energized bus removes its
    /// supply, so it must not draw during an outage.
    #[test]
    fn grid_outage_removes_crankcase_heater_draw() {
        let cfg = ac_config();

        // Cold outdoor (below the 12.8 °C crankcase threshold), zone below
        // setpoint → compressor off, crankcase heater normally draws.
        let env_cold = env(20.0, 0.008, 15.0, 5.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env_cold).unwrap();
        eq.update_control(&env_cold);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_cold, Duration::from_secs(60), &mut ports)
            .unwrap();
        let crankcase_w = eq.telemetry().get(tk::CRANKCASE_KW).unwrap_or(0.0);
        assert!(
            crankcase_w > 0.0,
            "crankcase heater should draw below threshold OAT with compressor off"
        );

        // Same conditions during an outage: zero draw.
        let mut env_outage = env(20.0, 0.008, 15.0, 5.0);
        env_outage.grid.voltage_pu = 0.0;
        let mut eq2 = AirConditioner::new(cfg.clone());
        eq2.init(&cfg, &env_outage).unwrap();
        eq2.update_control(&env_outage);
        let mut ports2 = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq2.step(&env_outage, Duration::from_secs(60), &mut ports2)
            .unwrap();
        assert_eq!(eq2.telemetry().get(tk::CRANKCASE_KW), Some(0.0));
        assert_eq!(
            ports2.electrical.load_power_w, 0.0,
            "crankcase heater must not draw from a dead bus"
        );
    }

    /// Zone relative humidity correctly tracked through the equipment. This
    /// validates the new computed-accessor pipeline (NAN -> error) doesn't cause
    /// issues with sane inputs.
    #[test]
    fn sane_zone_rh_passes_cooling_pipeline() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let env = env(28.0, 0.01, 18.0, 35.0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("sane zone RH should pass cooling pipeline");
    }

    #[test]
    fn zero_wet_bulb_does_not_reject_calculation() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };

        // 0.0°C wet-bulb is a valid winter condition and must not be rejected.
        let env_zero_wb = env(27.0, 0.01, 0.0, 35.0);
        eq.init(&cfg, &env_zero_wb).unwrap();
        eq.update_control(&env_zero_wb);
        eq.step(&env_zero_wb, Duration::from_secs(60), &mut ports)
            .expect("0.0°C wet-bulb is a valid winter condition and must not return an error");
    }

    /// The cooling core's SHR telemetry write, the witness for the
    /// census's one-allocation-per-cooling-step site: a write that
    /// built a fresh owned key on every cooling step would allocate
    /// once per cooling step, every cooling step. The step writes
    /// through the lazy `set_cached`: its fallback registers the key at
    /// the first cooling step (the contract's null-until-first-cooling
    /// timeline kept, so a never-cooled unit's output cell stays null)
    /// and its slot updates in place after it, so every cooling step after
    /// the first is zero, and the end-of-step snapshot has no new key to
    /// absorb after the registration step.
    #[test]
    fn cooling_shr_telemetry_write_is_allocation_free() {
        let cfg = ac_config_with(|typed| typed.startup_cd = Some(0.0));
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        // The first cooling step pays the key's registration shape.
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            eq.telemetry().get(tk::SHR).is_some(),
            "a cooling step publishes the sensible heat ratio"
        );
        let _ = super::cooling_shr_telemetry_site();

        for _ in 0..4 {
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        }
        let total = super::cooling_shr_telemetry_site();
        assert_eq!(
            total, 0,
            "the SHR telemetry write allocated {total} times over the 4 \
             cooling steps after the first"
        );
    }

    #[test]
    fn crankcase_heater_draws_when_off_and_cold() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(22.0, 0.008, 15.0, 5.0);
        eq.init(&cfg, &env).unwrap();

        eq.update_control(&env);
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!((ports.electrical.net_active_w() - 50.0).abs() < 1.0);
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
    }

    #[test]
    fn sensible_and_latent_sum_to_total_cooling() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &env).unwrap();

        eq.update_control(&env);
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let sens = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0);
        let lat = eq.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        let fan_heat_w = fan_w;

        // Telemetry reports served cooling (sensible + latent) before fan-heat offset.
        // Port thermal sensible includes fan waste heat: gain = -sensible + fan_heat.
        // So: telemetry_total = -(port_sensible + port_latent) + fan_heat.
        let telemetry_total = sens + lat;
        let port_total = -(ports.thermal[0].sensible_gain_w + ports.thermal[0].latent_gain_w);
        assert!(
            (telemetry_total - (port_total + fan_heat_w)).abs() < 1e-6,
            "telemetry total {telemetry_total} != port total {port_total} + fan heat {fan_heat_w}",
        );
    }

    #[test]
    fn shr_drops_with_higher_humidity_ratio() {
        // This test exercises SHR coil physics; disable the startup ramp (c_d=0)
        // so it does not obscure the result on the first step.
        let cfg = ac_config_with(|typed| typed.startup_cd = Some(0.0));

        let mut eq_low = AirConditioner::new(cfg.clone());
        let mut eq_high = AirConditioner::new(cfg.clone());

        let mut ports_low = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let mut ports_high = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };

        let env_low = env(28.0, 0.0075, 18.0, 35.0);
        let env_high = env(28.0, 0.0150, 22.0, 35.0);

        eq_low.init(&cfg, &env_low).unwrap();
        eq_high.init(&cfg, &env_high).unwrap();

        eq_low.update_control(&env_low);
        eq_low
            .step(&env_low, Duration::from_secs(60), &mut ports_low)
            .unwrap();
        eq_high.update_control(&env_high);
        eq_high
            .step(&env_high, Duration::from_secs(60), &mut ports_high)
            .unwrap();

        let shr_low = eq_low.telemetry().get(tk::SHR).unwrap_or(1.0);
        let shr_high = eq_high.telemetry().get(tk::SHR).unwrap_or(1.0);
        assert!(shr_high < shr_low, "shr_high={shr_high}, shr_low={shr_low}");
    }

    #[test]
    fn state_round_trip_preserves_cycle_state() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(28.0, 0.01, 19.0, 35.0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(restored.telemetry().get(tk::OPERATING_MODE), Some(2.0));
        assert!(restored.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0) > 0.0);
    }

    /// Central AC uses the canonical SI airflow ratio for central cooling.
    /// Reference provenance is RESNET HERS Addendum 82 / OpenStudio-HPXML defaults.
    #[test]
    fn ac_uses_default_airflow_ratio() {
        let expected = crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W;

        let cfg = ac_config();
        let eq = AirConditioner::new(cfg.clone());
        assert_eq!(
            eq.core.hvac.config.equipment_type,
            crate::hvac::hvac_core::HvacEquipmentType::AcCooler,
        );
        // Tolerance 1e-9: uom ft³ constant (0.02831685) differs from NIST-exact
        // (0.028316846592) by ~3 ppm; implementation uses the NIST constant.
        assert!(
            (eq.core.hvac.config.airflow_m3_s_per_w - expected).abs() < 1e-9,
            "Central AC default airflow mismatch, got {} m3/s/W",
            eq.core.hvac.config.airflow_m3_s_per_w
        );

        let environment = env(27.0, 0.010, 19.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).expect("init must succeed");
        assert!(
            (eq.core.hvac.config.airflow_m3_s_per_w - expected).abs() < 1e-9,
            "init() must preserve default airflow ratio, got {} m3/s/W",
            eq.core.hvac.config.airflow_m3_s_per_w
        );
    }

    #[test]
    fn registry_registers_ochre_names_with_thermal_stage() {
        let registry = EquipmentRegistry::new();

        let ac = registry.create("Air Conditioner", ac_config()).unwrap();
        assert_eq!(ac.descriptor().stage, ExecutionStage::Thermal);

        let room = registry.create("Room AC", room_ac_config()).unwrap();
        assert_eq!(room.descriptor().stage, ExecutionStage::Thermal);
    }

    #[test]
    fn room_ac_duct_dse_is_one() {
        let cfg = room_ac_config();
        let mut eq = RoomAC::new(cfg.clone());
        let environment = env(27.0, 0.010, 19.0, 35.0);
        eq.init(&cfg, &environment).unwrap();
        assert!(
            (eq.core.hvac.config.duct_dse - 1.0).abs() < f64::EPSILON,
            "Room AC duct_dse must be 1.0, got {}",
            eq.core.hvac.config.duct_dse
        );
        assert!(
            eq.core.hvac.config.duct_zone_id.is_none(),
            "Room AC must have no duct zone"
        );
    }

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` (presence rules and the
    /// mode/flow guard). Pre-fix, the restore published
    /// `CoreOutput::default()` — all fields `None` against the declared
    /// capabilities (ELECTRIC/HAS_MODE/THERMAL/HAS_SPEED/HAS_SETPOINT/
    /// HAS_COP/REACTIVE). The GSHP/WSHP cooler wrappers (which delegate
    /// `load_state` to this type) are gated in cooler.rs's own tests —
    /// their outer-field rebuild is a distinct mechanism.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let environment = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg);
        restored.init(&ac_config(), &environment).unwrap();
        restored.load_state(&state).unwrap();
        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("an air conditioner checkpoint must restore a contract-valid output");
    }

    /// Three idle steps against the shared ports: the zone sits below the
    /// cooling band, so the thermostat never calls and no step cools.
    fn step_idle_windows(eq: &mut AirConditioner, ports: &mut PortSlots) {
        for second in [0, 60, 120] {
            let env = env_at_second(20.0, 20.0, second);
            eq.update_control(&env);
            eq.step(&env, Duration::from_secs(60), ports).unwrap();
            ports.zero();
        }
    }

    /// The null-until-first-cooling contract (`default_telemetry`: no SHR
    /// insert, the step writes the key only when the step's sensible cooling
    /// is above 0) holds on the restore path: a never-cooled unit's
    /// checkpoint round trip restores exactly the continuously-run twin's
    /// telemetry key set. The checkpoint's blob carries the step's five
    /// telemetry values; the SHR value's presence among them is the
    /// registration state of the one channel whose registration is state,
    /// and the rest of the map's registration set is not carried (the
    /// target's init rebuilds it). The carried values are the checkpoint's;
    /// every other key keeps the target's value until a step rewrites it,
    /// and the last-cooling markers the observe feature writes, and the
    /// high-side clamp marker, are written only by a cooling step, so an
    /// idle step never rewrites them: the pin is the key set. The restore's
    /// unconditional `tk::SHR` insert added a key the continuous twin never
    /// holds, a `shr` cell the unit never publishes.
    #[test]
    fn restored_never_cooled_map_matches_the_never_restored_twin() {
        let cfg = ac_config();
        let environment = env(20.0, 0.008, 15.0, 20.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        step_idle_windows(&mut eq, &mut ports);
        let state = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&state).unwrap();

        let mut twin = AirConditioner::new(cfg.clone());
        twin.init(&cfg, &environment).unwrap();
        step_idle_windows(&mut twin, &mut ports);

        let mut restored_keys: Vec<&str> = restored.telemetry().keys().collect();
        restored_keys.sort_unstable();
        let mut twin_keys: Vec<&str> = twin.telemetry().keys().collect();
        twin_keys.sort_unstable();

        assert!(
            !restored_keys.contains(&tk::SHR),
            "a restored never-cooled unit's map must not carry an shr key"
        );
        assert_eq!(
            restored_keys,
            twin_keys,
            "the restored never-cooled map ({} keys) must carry exactly the \
             continuously-run twin's keys ({} keys)",
            restored_keys.len(),
            twin_keys.len()
        );
    }

    /// Once cooled, the key persists with the last cooling step's value: the
    /// step's write is `set_or_register` (registered at the first cooling
    /// step, updated in place after) and an idle step leaves it alone, so a
    /// cooled-then-idle unit still carries the key at checkpoint time and
    /// the restore brings it back with that value. Gating the restore's
    /// write on the unit's activity at the checkpoint instant would lose the
    /// key for exactly this idle-after-cooling unit.
    #[test]
    fn restored_cooled_then_idle_map_keeps_the_last_shr() {
        let cfg = ac_config();
        let cool_env = env_at_second(28.0, 35.0, 0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &cool_env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&cool_env);
        eq.step(&cool_env, Duration::from_secs(60), &mut ports)
            .unwrap();
        ports.zero();
        let last_shr = eq
            .telemetry()
            .get(tk::SHR)
            .expect("the cooling step registers the shr key");

        step_idle_windows(&mut eq, &mut ports);
        assert_eq!(
            eq.telemetry().get(tk::SHR),
            Some(last_shr),
            "an idle step leaves the last cooling value in the map"
        );
        let state = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &cool_env).unwrap();
        restored.load_state(&state).unwrap();

        let mut twin = AirConditioner::new(cfg.clone());
        twin.init(&cfg, &cool_env).unwrap();
        twin.update_control(&cool_env);
        twin.step(&cool_env, Duration::from_secs(60), &mut ports)
            .unwrap();
        ports.zero();
        step_idle_windows(&mut twin, &mut ports);

        assert_eq!(
            restored.telemetry().get(tk::SHR),
            Some(last_shr),
            "the restored cooled-then-idle unit keeps the last cooling value"
        );
        let mut restored_keys: Vec<&str> = restored.telemetry().keys().collect();
        restored_keys.sort_unstable();
        let mut twin_keys: Vec<&str> = twin.telemetry().keys().collect();
        twin_keys.sort_unstable();
        assert_eq!(
            restored_keys, twin_keys,
            "the restored cooled-then-idle map must carry exactly the \
             continuously-run twin's keys"
        );
    }

    /// A checkpoint replaces the whole run state, the telemetry timeline
    /// included: loading a never-cooled unit's blob (no `shr` key) into a
    /// unit that cooled earlier must leave the never-cooled key set. The
    /// saved map is the contract; a key the blob never registered must not
    /// survive from the pre-restore run, or the same blob restores two
    /// different maps depending on the target's history. The blob's
    /// assembled base rides the same rule: the never-cooled source has
    /// none, so the target's pre-restore base must not survive beside the
    /// dropped key.
    #[test]
    fn restore_into_a_previously_cooled_unit_drops_the_stale_shr_key() {
        let cfg = ac_config();
        let cool_env = env_at_second(28.0, 35.0, 0);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };

        // The source: a never-cooled unit, its map without the key.
        let mut source = AirConditioner::new(cfg.clone());
        source.init(&cfg, &env(20.0, 0.008, 15.0, 20.0)).unwrap();
        step_idle_windows(&mut source, &mut ports);
        assert!(
            source.telemetry().get(tk::SHR).is_none(),
            "the source must never have cooled"
        );
        assert!(
            source.nominal_electric_draw_w().is_none(),
            "fixture: the never-cooled source reports no assembled base"
        );
        let state = source.save_state().unwrap();

        // The target: it cooled before the restore, so its map holds the
        // key the checkpoint's map does not.
        let mut target = AirConditioner::new(cfg.clone());
        target.init(&cfg, &cool_env).unwrap();
        target.update_control(&cool_env);
        target
            .step(&cool_env, Duration::from_secs(60), &mut ports)
            .unwrap();
        ports.zero();
        assert!(
            target.telemetry().get(tk::SHR).is_some(),
            "the target must hold the key before the restore"
        );
        assert!(
            target.nominal_electric_draw_w().is_some(),
            "fixture: the cooled target holds an assembled base before the restore"
        );

        target.load_state(&state).unwrap();
        assert!(
            target.telemetry().get(tk::SHR).is_none(),
            "the restored map must be the checkpoint's: no shr key survives \
             from the pre-restore run"
        );
        assert!(
            !target.telemetry().contains_key(tk::SHR),
            "the restored key set must not carry the pre-restore shr key"
        );
        assert!(
            target.nominal_electric_draw_w().is_none(),
            "the restored base is the checkpoint's: the never-cooled blob \
             carries none, so the pre-restore base must not survive"
        );
    }

    /// The checkpoint gate refuses the previous schema by name and by both
    /// versions. The previous blob persisted fraction-scaled post-DSE values,
    /// so its magnitudes are not the served values this build writes; the gate,
    /// not a decode attempt, is the answer. There is no migration.
    #[test]
    fn checkpoint_gate_refuses_the_previous_version_blob_naming_both_versions() {
        let cfg = ac_config();
        let environment = env(20.0, 0.008, 15.0, 20.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let mut blob = eq.save_state().unwrap();
        assert_eq!(
            u32::from_le_bytes(blob[..4].try_into().unwrap()),
            super::AC_CHECKPOINT_VERSION,
            "the saved blob carries the current schema token"
        );

        // The blob below is otherwise the valid current payload; only the
        // token claims the previous schema, so a refusal must come from the
        // gate.
        let previous = super::AC_CHECKPOINT_VERSION - 1;
        blob[..4].copy_from_slice(&previous.to_le_bytes());
        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        let err = restored
            .load_state(&blob)
            .expect_err("a previous-version blob must be refused by the gate");
        let msg = err.to_string();
        assert!(
            msg.contains("AirConditioner")
                && msg.contains(&format!("blob={previous}"))
                && msg.contains(&format!("expected={}", super::AC_CHECKPOINT_VERSION)),
            "the refusal must name the equipment and both versions; got: {msg}"
        );
        assert!(
            !msg.contains("postcard") && !msg.contains("deserialization failed"),
            "the refusal must come from the version gate, not a postcard decode; got: {msg}"
        );
    }

    /// The gate compares the token to this build's schema by inequality,
    /// not by order: a token from a schema after this one is refused by
    /// the same path, naming both versions. A checkpoint written by a
    /// newer build must never be decoded by an older one, which would
    /// read the newer payload's bytes as this schema's fields. Pinning
    /// the upper direction keeps a future "accept anything at least this
    /// version" relaxation of the gate failing here.
    #[test]
    fn checkpoint_gate_refuses_a_future_version_blob_naming_both_versions() {
        let cfg = ac_config();
        let environment = env(20.0, 0.008, 15.0, 20.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let mut blob = eq.save_state().unwrap();
        let future = super::AC_CHECKPOINT_VERSION + 1;
        // The blob below is otherwise the valid current payload; only the
        // token claims the future schema, so a refusal must come from the
        // gate.
        blob[..4].copy_from_slice(&future.to_le_bytes());
        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        let err = restored
            .load_state(&blob)
            .expect_err("a blob from a future schema must be refused by the current gate");
        let msg = err.to_string();
        assert!(
            msg.contains("AirConditioner")
                && msg.contains(&format!("blob={future}"))
                && msg.contains(&format!("expected={}", super::AC_CHECKPOINT_VERSION)),
            "the refusal must name the equipment and both versions; got: {msg}"
        );
        assert!(
            !msg.contains("postcard") && !msg.contains("deserialization failed"),
            "the refusal must come from the version gate, not a postcard decode; got: {msg}"
        );
    }

    /// A v6 checkpoint round-trips the served cooling telemetry and core
    /// sensible/latent flows at partial space fractions. The pre-v6 blob
    /// persisted gross values and is refused by the gate (see the version tests).
    #[test]
    fn checkpoint_round_trip_preserves_served_cooling_at_partial_fractions() {
        for sf in [0.0, 0.4, 1.0] {
            let cfg = ac_config_with(|typed| typed.fraction_load_served = Some(sf));
            let environment = env(28.0, 0.010, 19.0, 35.0);
            let mut source = AirConditioner::new(cfg.clone());
            source.init(&cfg, &environment).unwrap();
            source.update_control(&environment);
            let mut source_ports = PortSlots::from_declarations(source.ports());
            source
                .step(&environment, Duration::from_secs(60), &mut source_ports)
                .unwrap();
            let saved_sensible = source
                .telemetry()
                .get(tk::SENSIBLE_COOLING_W)
                .unwrap_or(0.0);
            let saved_latent = source.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0);
            let state = source.save_state().unwrap();

            let mut restored = AirConditioner::new(cfg.clone());
            restored.init(&cfg, &environment).unwrap();
            restored.load_state(&state).unwrap();
            assert_eq!(
                restored
                    .telemetry()
                    .get(tk::SENSIBLE_COOLING_W)
                    .unwrap_or(0.0),
                saved_sensible,
                "sf={sf}: restored sensible cooling must match the saved served value"
            );
            assert_eq!(
                restored
                    .telemetry()
                    .get(tk::LATENT_COOLING_W)
                    .unwrap_or(0.0),
                saved_latent,
                "sf={sf}: restored latent cooling must match the saved served value"
            );
            assert_eq!(
                restored.core_output().flows.sensible_cooling_w,
                Some(-saved_sensible),
                "sf={sf}: the restored core flow must carry the saved served sensible cooling"
            );
            assert_eq!(
                restored.core_output().flows.latent_cooling_w,
                Some(-saved_latent),
                "sf={sf}: the restored core flow must carry the saved served latent cooling"
            );
            hares_types::validate_core_contract(
                restored.descriptor(),
                restored.core_output(),
                &mut Vec::new(),
            )
            .expect("the restored cooling output must satisfy the core contract");
        }
    }

    #[test]
    fn room_ac_step_produces_cooling() {
        let cfg = room_ac_config();
        let mut eq = RoomAC::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let environment = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let sens = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0);
        let elec = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(
            sens > 0.0,
            "sensible_cooling_w must be positive (magnitude), got {sens}"
        );
        assert!(elec > 0.0, "electric_w must be positive, got {elec}");
        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "thermal port sensible gain must be negative (cooling), got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    #[test]
    fn room_ac_no_duct_zone_entry() {
        let cfg = room_ac_config();
        let mut eq = RoomAC::new(cfg.clone());
        let environment = env(27.0, 0.010, 19.0, 35.0);
        eq.init(&cfg, &environment).unwrap();

        let fracs = &eq.core.hvac.config.zone_heat_fractions;
        assert_eq!(
            fracs.len(),
            1,
            "Room AC must have exactly one zone heat fraction entry, got {fracs:?}"
        );
        assert_eq!(fracs[0].0, ZoneId(1));
        assert!(
            (fracs[0].1 - 1.0).abs() < f64::EPSILON,
            "Room AC zone heat fraction must be 1.0, got {}",
            fracs[0].1
        );
    }

    #[test]
    fn room_ac_default_fan_power_is_zero_without_phantom_blower() {
        let cfg = room_ac_config();
        let mut eq = RoomAC::new(cfg.clone());
        let environment = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &environment).unwrap();
        assert_eq!(
            eq.core.hvac.config.fan_power_w_per_m3_s, 0.0,
            "an absent RoomAcConfig specific fan power must inject no separate blower draw"
        );

        let zone = &environment.zones[0];
        let (_, entering_db_c) = eq
            .core
            .coil_entering_flow_and_db(3_500.0, zone, &environment);
        assert_eq!(
            entering_db_c.to_bits(),
            zone.temperature_c.to_bits(),
            "a zero-fan Room AC must not heat the coil entering air"
        );

        assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let tel = eq.telemetry();
        assert_eq!(
            tel.get(tk::FAN_KW),
            Some(0.0),
            "FAN_KW must be published as zero"
        );
        assert_eq!(
            tel.get(tk::FAN_HEAT_W),
            Some(0.0),
            "FAN_HEAT_W must be published as zero"
        );
        let coil_sensible = tel
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .expect("coil sensible cooling published");
        assert!(
            coil_sensible > 1.0,
            "the room AC must deliver coil sensible cooling, got {coil_sensible}"
        );
        let served_sensible = tel
            .get(tk::SENSIBLE_COOLING_W)
            .expect("served sensible cooling published");
        assert!(
            (served_sensible - coil_sensible).abs() < 1e-12,
            "at DSE 1.0 net sensible {served_sensible} must equal coil sensible {coil_sensible}"
        );
        assert!(
            (ports.thermal[0].sensible_gain_w + coil_sensible).abs() < 1e-9,
            "the zone's net sensible gain {} must equal the coil sensible cooling \
             -{coil_sensible}: no phantom fan heat may reduce it",
            ports.thermal[0].sensible_gain_w
        );
        let core_sensible = eq
            .core_output()
            .flows
            .sensible_cooling_w
            .expect("core output sensible cooling");
        assert!(
            (core_sensible + coil_sensible).abs() < 1e-9,
            "core output sensible cooling {core_sensible} must equal -{coil_sensible}"
        );
    }

    #[test]
    fn room_ac_explicit_specific_fan_power_drives_blower_and_heats_entering_air() {
        let cfg = room_ac_config_with(|typed| typed.fan_power_w_per_m3_s = Some(500.0));
        let mut eq = RoomAC::new(cfg.clone());
        let environment = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &environment).unwrap();
        assert_eq!(eq.core.hvac.config.fan_power_w_per_m3_s, 500.0);

        let zone = &environment.zones[0];
        let (_, entering_db_c) = eq
            .core
            .coil_entering_flow_and_db(3_500.0, zone, &environment);
        assert!(
            entering_db_c > zone.temperature_c,
            "an explicit fan power must warm the coil entering air above zone {:.6} C, \
             got {entering_db_c}",
            zone.temperature_c
        );

        assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let tel = eq.telemetry();
        let fan_kw = tel.get(tk::FAN_KW).expect("fan power published");
        let fan_heat_w = tel.get(tk::FAN_HEAT_W).expect("fan heat published");
        assert!(fan_kw > 0.0, "explicit fan override must draw power");
        assert_eq!(fan_heat_w, fan_kw, "fan shaft heat equals the fan draw");
        let coil_sensible = tel
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .expect("coil sensible cooling published");
        let expected_net = -coil_sensible + fan_heat_w;
        assert!(
            (ports.thermal[0].sensible_gain_w - expected_net).abs() < 1e-6,
            "the zone net sensible gain {} must net the fan heat {fan_heat_w} \
             against coil sensible {coil_sensible}",
            ports.thermal[0].sensible_gain_w
        );
    }

    #[test]
    fn room_ac_reinit_resets_explicit_fan_power_to_zero() {
        let environment = env(28.0, 0.012, 20.0, 35.0);
        let explicit_cfg = room_ac_config_with(|typed| typed.fan_power_w_per_m3_s = Some(500.0));
        let default_cfg = room_ac_config();
        let mut eq = RoomAC::new(explicit_cfg.clone());
        eq.init(&explicit_cfg, &environment).unwrap();
        assert_eq!(eq.core.hvac.config.fan_power_w_per_m3_s, 500.0);

        eq.init(&default_cfg, &environment).unwrap();
        assert_eq!(
            eq.core.hvac.config.fan_power_w_per_m3_s, 0.0,
            "re-initialization with an absent override must clear the previous fan power"
        );
        assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            eq.telemetry().get(tk::FAN_KW),
            Some(0.0),
            "the re-initialized room AC must publish zero separate fan power"
        );
    }

    #[test]
    fn typed_ac_eir_sets_expected_eir() {
        let cfg = super::typed_ac_test_config(0.25);
        let mut eq = AirConditioner::new(cfg.clone());
        let environment = env(27.0, 0.010, 19.0, 35.0);
        eq.init(&cfg, &environment).unwrap();

        let expected = 0.25;
        let actual = eq.core.hvac.config.eir_by_stage[0];
        assert!(
            (actual - expected).abs() < 1e-9,
            "typed eir=0.25 must be preserved, got {actual}"
        );
    }

    #[test]
    fn typed_stage_eir_overrides_base_eir() {
        let mut typed = super::typed_ac_test_config(0.25)
            .typed::<CentralAirConditionerConfig>()
            .expect("typed central AC config");
        // Intentionally contradictory legacy efficiency; SI-native stage EIR must win.
        typed.eir = 0.8;
        typed.stage_eirs = Some(vec![0.30]);
        typed.stage_capacities_w = Some(vec![typed.capacity_w]);

        let cfg =
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed)
                .unwrap();
        let mut eq = AirConditioner::new(cfg.clone());
        let environment = env(27.0, 0.010, 19.0, 35.0);
        eq.init(&cfg, &environment).unwrap();

        assert_eq!(
            eq.core.hvac.config.eir_by_stage,
            vec![0.30],
            "SI stage_eirs must override eir-derived EIR"
        );
    }

    #[test]
    fn room_ac_vs_central_different_dse() {
        let central_with_duct_losses = ac_config_with(|typed| {
            typed.capacity_w = 3_500.0;
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.duct.dse_cool = Some(0.80);
        });
        let central_no_duct_losses = ac_config_with(|typed| {
            typed.capacity_w = 3_500.0;
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.duct.dse_cool = Some(1.0);
        });

        let environment = env(28.0, 0.012, 20.0, 35.0);

        let mut with_losses = AirConditioner::new(central_with_duct_losses.clone());
        with_losses
            .init(&central_with_duct_losses, &environment)
            .unwrap();
        let mut ports_with_losses = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        with_losses.update_control(&environment);
        with_losses
            .step(
                &environment,
                Duration::from_secs(60),
                &mut ports_with_losses,
            )
            .unwrap();

        let mut no_losses = AirConditioner::new(central_no_duct_losses.clone());
        no_losses
            .init(&central_no_duct_losses, &environment)
            .unwrap();
        let mut ports_no_losses = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        no_losses.update_control(&environment);
        no_losses
            .step(&environment, Duration::from_secs(60), &mut ports_no_losses)
            .unwrap();

        let central_cooling = -ports_with_losses.thermal[0].sensible_gain_w;
        let no_loss_cooling = -ports_no_losses.thermal[0].sensible_gain_w;
        assert!(
            central_cooling > 0.0,
            "central AC must produce cooling, got {central_cooling}"
        );
        assert!(
            no_loss_cooling > 0.0,
            "central AC (dse=1.0) must produce cooling, got {no_loss_cooling}"
        );
        assert!(
            no_loss_cooling > central_cooling,
            "Central AC with DSE=1.0 must deliver more cooling to zone ({no_loss_cooling:.1} W) \
             than central AC with DSE=0.80 ({central_cooling:.1} W)"
        );
    }

    /// Room AC uses the canonical SI airflow ratio for room cooling.
    /// Reference provenance is manufacturer/AHRI room-unit airflow medians.
    #[test]
    fn room_ac_airflow_rate() {
        let expected = crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W;

        // Construction-time default is central-cooling airflow; init() overrides to room-AC airflow.
        let environment = env(27.0, 0.010, 19.0, 35.0);
        let cfg = room_ac_config();
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &environment).expect("init must succeed");
        assert!(
            (eq.core.hvac.config.airflow_m3_s_per_w - expected).abs() < 1e-9,
            "RoomAC airflow must equal the typed SI default after init(), got {} m3/s/W",
            eq.core.hvac.config.airflow_m3_s_per_w
        );
    }

    /// Two-speed AC selects the high stage when load fraction exceeds
    /// `low_speed_capacity_fraction` (default 0.72 per OCHRE/AHRI), and the low stage otherwise.
    /// With `hysteresis_c=0.1` the thermostat activates at zone_temp > 24.08 and the
    /// band-relative load fraction governs the stage choice:
    ///   zone 24.4°C → load_fraction = (24.4-23.98)/0.1 → 1.0 > 0.5 → stage 1 (8 000 W)
    ///   zone 24.1°C → load_fraction = (24.1-23.98)/0.1 = 0.2+ → stage 0 (4 000 W)
    /// The test verifies that two-speed stage selection routes to different capacity
    /// stages by observing the resulting electrical draw.
    #[test]
    fn two_speed_ac_draws_more_power_at_high_load_than_moderate_load() {
        // Zero hysteresis so activation threshold equals setpoint, not setpoint+1.
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.stage_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.33, 0.33]);
        });

        // load_fraction = (zone - 24) / 0.5; 24.4 → 0.8 > 0.5 → high stage
        let env_high_load = env(24.4, 0.010, 18.0, 35.0);
        // load_fraction = (24.1 - 24) / 0.5 = 0.2 ≤ 0.5 → low stage
        let env_low_load = env(24.1, 0.010, 18.0, 35.0);

        let mut eq_high = AirConditioner::new(cfg.clone());
        eq_high.init(&cfg, &env_high_load).unwrap();
        let mut ports_high = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_high.update_control(&env_high_load);
        eq_high
            .step(&env_high_load, Duration::from_secs(60), &mut ports_high)
            .unwrap();
        let kw_high = eq_high.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        let mut eq_low = AirConditioner::new(cfg.clone());
        eq_low.init(&cfg, &env_low_load).unwrap();
        let mut ports_low = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_low.update_control(&env_low_load);
        eq_low
            .step(&env_low_load, Duration::from_secs(60), &mut ports_low)
            .unwrap();
        let kw_low = eq_low.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        assert!(
            kw_high > 0.0,
            "high-stage AC must draw positive electrical power, got {kw_high}"
        );
        assert!(
            kw_low > 0.0,
            "low-stage AC must draw positive electrical power, got {kw_low}"
        );
        assert!(
            kw_high > kw_low,
            "high-stage draw ({kw_high:.4} kW) must exceed low-stage draw ({kw_low:.4} kW)"
        );
    }

    /// A single-speed AC's fractional cooling at a fine timestep comes from
    /// the solver's IdealCapacity request: the request sets PLR, the Stage 0
    /// PLF curve sets the cycling degradation, RTF is PLR / PLF, and the
    /// delivered sensible cooling closes on the request.
    #[test]
    fn single_speed_cooling_call_delivers_the_solver_request_at_fine_timestep() {
        let cfg = ac_config_with(|typed| {
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(26.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let stage0 = independent_ideal_stages(&environment, &eq.core)[0];
        let request_w = -4_000.0;
        let expected_plr = -request_w / (stage0.shr * stage0.capacity_w - stage0.blower_fan_w);
        let cd = eq.core.hvac.runtime.plf_cooling_degradation_coeff;
        let expected_plf = (1.0 - cd * (1.0 - expected_plr)).clamp(0.7, 1.0);
        let expected_rtf = expected_plr / expected_plf;

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
        assert_eq!(
            eq.core.hvac.runtime.duty_cycle.to_bits(),
            1.0_f64.to_bits(),
            "the standalone control pass must command full duty"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let sensible_w = ports.thermal[0].sensible_gain_w;
        assert!(
            (sensible_w - request_w).abs() < 1e-6,
            "served-zone sensible delivery must close on {request_w} W, got {sensible_w}"
        );
        assert!(
            (eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(f64::NAN) - expected_plr).abs()
                < 1e-12
        );
        assert!(
            (eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap_or(f64::NAN) - expected_plf).abs()
                < 1e-12
        );
        assert!(
            (eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(f64::NAN) - expected_rtf).abs()
                < 1e-12
        );
        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(f64::NAN);
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(f64::NAN);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(f64::NAN);
        assert!((electric_w - (compressor_w + fan_w)).abs() < 1e-9);
        assert!((electric_w - ports.electrical.load_power_w).abs() < 1e-9);
        assert_eq!(
            eq.take_health_counts().ideal_capacity_unsolved_steps,
            0,
            "a solved step is not a starvation"
        );
    }

    #[test]
    fn partial_bus_availability_scales_cooling_and_moisture_outputs() {
        let cfg = ac_config_with(|typed| typed.startup_cd = None);
        let run = |state: &EnvironmentState| {
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            eq.update_control(state);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(state, Duration::from_secs(60), &mut ports).unwrap();
            (eq, ports)
        };

        let full = run(&env(27.0, 0.012, 20.0, 35.0));
        let mut transfer_env = env(27.0, 0.012, 20.0, 35.0);
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        for key in [
            tk::SENSIBLE_COOLING_W,
            tk::LATENT_COOLING_W,
            tk::MAIN_POWER_KW,
            tk::FAN_KW,
        ] {
            let full_value = full.0.telemetry().get(key).unwrap();
            let partial_value = partial.0.telemetry().get(key).unwrap();
            assert!(full_value > 0.0, "fixture: {key} must be active");
            assert!(
                (partial_value - full_value * 0.5).abs() < 1e-9 * full_value,
                "{key} must follow the energized fraction: full {full_value}, partial {partial_value}"
            );
        }
        assert!(
            (partial.1.humidity[0].moisture_mass_flow_kg_s
                - full.1.humidity[0].moisture_mass_flow_kg_s * 0.5)
                .abs()
                < 1e-12
        );
    }

    #[test]
    fn partial_bus_availability_composes_without_space_fraction_scaling() {
        let sf = 0.4;
        let avail = 0.5;
        // The declared fraction no longer scales the served surface, so the
        // partial-availability factor is the availability alone.
        let combined_factor = avail;
        let run = |fraction: f64, energized_fraction: f64| {
            let cfg = ac_config_with(|typed| {
                typed.startup_cd = None;
                typed.fraction_load_served = Some(fraction);
                typed.duct.dse_cool = Some(0.8);
            });
            let mut state = env(27.0, 0.012, 20.0, 35.0);
            if energized_fraction < 1.0 {
                state.grid.voltage_pu = 0.0;
                state.grid.island_bus_voltage_pu = Some(1.0);
                state.grid.main_energized_fraction = energized_fraction;
            }
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &state).unwrap();
            eq.update_control(&state);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&state, Duration::from_secs(60), &mut ports)
                .unwrap();
            (eq, ports)
        };

        let (base_eq, base_ports) = run(1.0, 1.0);
        let (_sf_eq, sf_ports) = run(sf, 1.0);
        let (both_eq, both_ports) = run(sf, avail);

        for key in [
            tk::SENSIBLE_COOLING_W,
            tk::LATENT_COOLING_W,
            tk::COIL_SENSIBLE_COOLING_W,
            tk::COIL_LATENT_COOLING_W,
            tk::LATENT_GAINS_W,
            tk::FAN_HEAT_W,
            tk::DUCT_LOSS_W,
            tk::ELECTRIC_KW,
            tk::MAIN_POWER_KW,
            tk::COMPRESSOR_KW,
            tk::FAN_KW,
        ] {
            let base_v = base_eq.telemetry().get(key).unwrap();
            let both_v = both_eq.telemetry().get(key).unwrap();
            assert!(base_v > 0.0, "fixture: {key} must be active");
            assert!(
                (both_v - base_v * combined_factor).abs() < 1e-9 * base_v,
                "{key} must scale by availability ({combined_factor}): base {base_v}, both {both_v}"
            );
        }

        assert!(
            (both_ports.thermal[0].sensible_gain_w
                - base_ports.thermal[0].sensible_gain_w * combined_factor)
                .abs()
                < 1e-9 * base_ports.thermal[0].sensible_gain_w.abs(),
            "sensible thermal port must scale by availability"
        );
        assert!(
            (both_ports.thermal[0].latent_gain_w
                - base_ports.thermal[0].latent_gain_w * combined_factor)
                .abs()
                < 1e-9 * base_ports.thermal[0].latent_gain_w.abs(),
            "latent thermal port must scale by availability"
        );
        assert!(
            (both_ports.humidity[0].moisture_mass_flow_kg_s
                - base_ports.humidity[0].moisture_mass_flow_kg_s * combined_factor)
                .abs()
                < 1e-12,
            "humidity port must scale by availability"
        );
        assert!(
            (both_ports.electrical.load_power_w + both_ports.electrical.switchover_unserved_w
                - sf_ports.electrical.load_power_w)
                .abs()
                < 1e-9 * sf_ports.electrical.load_power_w,
            "served + switchover_unserved must close against the full-step draw"
        );
        let base_cop = base_eq.core_output().performance.cop.unwrap();
        let both_cop = both_eq.core_output().performance.cop.unwrap();
        assert!(
            (both_cop - base_cop).abs() < 1e-9,
            "COP must stay invariant under partial sf and availability: base {base_cop}, both {both_cop}"
        );
    }

    /// A variable-speed starved cooling call (no solver request arrived)
    /// selects the top stage at full duty, delivers the top stage's full-on
    /// capacity, and records the starvation in the health counter.
    #[test]
    fn variable_speed_starved_cooling_call_runs_top_stage_and_records_starvation() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.25; 4]);
            typed.stage_shrs = Some(vec![0.75; 4]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(26.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal
        );
        let top_index = eq.core.hvac.config.cooling_capacities_w.len() - 1;
        assert!(top_index > 0, "the fixture must have a multi-stage ladder");

        assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, top_index,
            "the starved fallback must select the top speed stage"
        );
        assert_eq!(eq.core.hvac.runtime.last_speed_frac, 0.0);
        assert_eq!(eq.core.hvac.runtime.duty_cycle.to_bits(), 1.0_f64.to_bits());

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(
            eq.telemetry().get(tk::PART_LOAD_RATIO),
            Some(1.0),
            "the starved variable-speed step must deliver the top stage's full duty"
        );
        assert_eq!(eq.telemetry().get(tk::RUNTIME_FRACTION), Some(1.0));
        assert_eq!(eq.telemetry().get(tk::SPEED_INDEX), Some(top_index as f64));
        assert!(ports.thermal[0].sensible_gain_w < 0.0);
        assert_eq!(
            eq.take_health_counts().ideal_capacity_unsolved_steps,
            1,
            "the starvation is counted, never silent"
        );
    }

    #[test]
    fn central_four_speed_ac_uses_variable_speed_ideal() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.startup_cd = None;
        });
        let env = env(24.25, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal
        );
        assert_eq!(
            eq.core.hvac.runtime.startup.c_d, 0.0,
            "OCHRE 4-speed variable cooling should map to zero startup Cd"
        );
        let top_index = eq.core.hvac.config.cooling_capacities_w.len() - 1;

        eq.update_control(&env);
        assert_eq!(eq.core.hvac.runtime.last_speed_index, top_index);
        assert!(
            (eq.core.hvac.runtime.duty_cycle - 1.0).abs() < 1e-9,
            "a starved variable-speed cooling call falls back to full top-stage duty; got {}",
            eq.core.hvac.runtime.duty_cycle
        );
    }

    /// F2's witness: the compressor's draw evaluates the unit row (the
    /// recorded Hajagos & Danai cooling row, as fitted) at the ACTUAL bus
    /// voltage. At the parent the compressor drew 600.074966 W at 0.7 pu
    /// and 599.910799 W at 0.5 pu (a 0.164 W change across a 0.2 pu
    /// sag) while the row predicts 0.991 and 1.145 (a +15.5 percent
    /// rise, 93 W on this class). The recorded deep-sag decision governs:
    /// the elevation is the measured static draw of the family.
    #[test]
    fn compressor_draw_follows_the_recorded_row_at_deep_sag() {
        let cfg = ac_config_with(|typed| {
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        let environment = env_at_second(27.0, 35.0, 0);

        let step_once = |voltage_pu: f64| -> f64 {
            let mut env_run = env_at_second(27.0, 35.0, 0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.update_control(&env_run);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0)
        };

        let p_nominal = step_once(1.0);
        let p_half = step_once(0.5);
        assert!(p_nominal > 0.0, "fixture: the compressor must run");
        let row = hares_physics::zip::zip_defaults_for_class("Air Conditioner").expect("class row");
        let raw_multiplier = row.zp * 0.5 * 0.5 + row.ip * 0.5 + row.pp;
        assert!(
            raw_multiplier > 1.1,
            "fixture: the recorded row must elevate at 0.5 pu, got {raw_multiplier}"
        );
        let expected = p_nominal * raw_multiplier;
        assert!(
            (p_half - expected).abs() < 1e-9,
            "the compressor at 0.5 pu must draw the row's evaluated response \
             ({expected}), got {p_half} (the pinned constant-power draw)"
        );
        assert!(
            (p_half - p_nominal).abs() > 0.05 * p_nominal,
            "the pinned flat line must be gone: {p_half} vs {p_nominal}"
        );
    }

    /// Z2's witness: the unit's reported nominal draw is its components'
    /// pre-scaling sum, so a multi-component moment's premise weight and
    /// `deep_sag_scale` are the assembled ones. The nominal run's total
    /// draw *is* the nominal (every multiplier is exactly 1.0 at the
    /// reference voltage) and its telemetry components are the nominal
    /// component draws; each component evaluates its own row at 0.5 pu
    /// (the compressor row as fitted: 1.6 x 0.25 - 2.69 x 0.5 + 2.09 =
    /// 1.145; the fan row: 0.26 x 0.25 + 0.9 x 0.5 - 0.16 = 0.355; the
    /// crankcase heater the impedance share, 0.25). The premise aggregate
    /// that un-scales the unit's total through the compressor row alone
    /// (the parent's normalization) would weight this composition
    /// 1062 W against the true 1200 W-class nominal and publish 1.145
    /// against the assembled response.
    #[test]
    fn reported_nominal_draw_is_the_components_pre_scaling_sum() {
        let cfg = ac_config_with(|typed| {
            typed.startup_cd = None;
        });
        let environment = env_at_second(27.0, 35.0, 0);

        let run = |voltage_pu: f64| -> AirConditioner {
            let mut env_run = env_at_second(27.0, 35.0, 0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.update_control(&env_run);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq
        };
        let component_w = |eq: &AirConditioner, key: &str| {
            let w = eq.telemetry().get(key).unwrap_or(f64::NAN);
            assert!(w.is_finite(), "fixture: {key} must be finite");
            w
        };

        let nominal_unit = run(1.0);
        let sag_unit = run(0.5);
        let nominal_total = component_w(&nominal_unit, tk::ELECTRIC_KW);
        assert!(nominal_total > 0.0, "fixture: the unit must run");

        // The reported nominal draw: the components' pre-scaling sum, the
        // nominal run's own total draw.
        let reported_nominal = sag_unit
            .nominal_electric_draw_w()
            .expect("the stepped unit drew power");
        assert!(
            (reported_nominal - nominal_total).abs() < 1e-6 * nominal_total,
            "the reported nominal draw must be the components' pre-scaling \
             sum ({nominal_total}), got {reported_nominal}"
        );

        // The assembled response: the hand computation over the components'
        // own rows, and the stepped run's total must evaluate it.
        let compressor_n = component_w(&nominal_unit, tk::COMPRESSOR_KW);
        let fan_n = component_w(&nominal_unit, tk::FAN_KW);
        let crank_n = component_w(&nominal_unit, tk::CRANKCASE_KW);
        let ac_row = hares_physics::zip::zip_defaults_for_class("Air Conditioner").expect("row");
        let fan_row = hares_physics::zip::zip_defaults_for_class("Ventilation Fan").expect("row");
        let m_compressor = ac_row.zp * 0.25 + ac_row.ip * 0.5 + ac_row.pp;
        let m_fan = fan_row.zp * 0.25 + fan_row.ip * 0.5 + fan_row.pp;
        let m_resistive = 0.25; // the crankcase heater: P = V²/R
        let nominal_component_w = compressor_n + fan_n + crank_n;
        let expected_scaled = compressor_n * m_compressor + fan_n * m_fan + crank_n * m_resistive;
        let expected_response = expected_scaled / nominal_component_w;
        let sag_total = component_w(&sag_unit, tk::ELECTRIC_KW);
        assert!(
            (sag_total - expected_scaled).abs() < 1e-6 * expected_scaled,
            "the 0.5 pu draw must be the components' own row evaluations \
             ({expected_scaled}), got {sag_total}"
        );
        let reported_response = sag_total / reported_nominal;
        assert!(
            (reported_response - expected_response).abs() < 1e-9,
            "the assembled response must be the hand computation \
             {expected_response}, got {reported_response} (the compressor \
             row alone evaluates {m_compressor})"
        );
    }

    /// The assembled base is part of the moment a checkpoint restores: the
    /// checkpointed step publishes its electric draw, so the base that
    /// un-scales it must travel in the same blob. Without the base a
    /// restored unit's premise read un-scales the checkpointed composition
    /// through the compressor row (the parent's dishonest answer for a
    /// multi-component moment) or, restored into a used instance, divides
    /// the checkpointed draw by the pre-restore step's base: the published
    /// response is then a function of the restore path, not of the state.
    #[test]
    fn checkpoint_restores_the_assembled_base_of_the_moment() {
        let cfg = ac_config_with(|typed| {
            typed.startup_cd = None;
        });
        let environment = env_at_second(27.0, 35.0, 0);

        let run = |voltage_pu: f64, load_fraction: Option<f64>| -> AirConditioner {
            let mut env_run = env_at_second(27.0, 35.0, 0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            if let Some(fraction) = load_fraction {
                // A one-step control multiplier: the step composes it into
                // the base and consumes it.
                eq.apply_control(&ControlSignal::LoadFraction { fraction })
                    .unwrap();
            }
            eq.update_control(&env_run);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq
        };
        let draw = |eq: &AirConditioner| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the unit must report its draw, got {other:?}"),
        };

        let half = run(0.5, Some(0.5));
        let half_base = half
            .nominal_electric_draw_w()
            .expect("the composed step reports its base");
        let half_draw = draw(&half);
        let half_shr = half
            .telemetry()
            .get(tk::SHR)
            .expect("the cooling step registers the shr key");
        let blob = half.save_state().expect("checkpoint");

        // A fresh instance restores the base with the draw the blob
        // carries: one moment, one pair of faces.
        let mut fresh = AirConditioner::new(cfg.clone());
        fresh.init(&cfg, &environment).unwrap();
        fresh.load_state(&blob).unwrap();
        assert_eq!(
            fresh.nominal_electric_draw_w(),
            Some(half_base),
            "the checkpoint publishes the moment's draw, so it must restore \
             the base that un-scales it"
        );
        assert_eq!(
            draw(&fresh).to_bits(),
            half_draw.to_bits(),
            "fixture: the restored draw is the checkpointed draw"
        );
        assert_eq!(
            fresh.telemetry().get(tk::SHR),
            Some(half_shr),
            "the restore carries the checkpointed shr beside the base: the \
             two faces travel in the same blob"
        );

        // A used instance's pre-restore base is not the checkpoint's: the
        // restore must replace it, never keep it.
        let mut used = run(0.5, None);
        assert_ne!(
            used.nominal_electric_draw_w(),
            Some(half_base),
            "fixture: the full-composition base differs from the half"
        );
        used.load_state(&blob).unwrap();
        assert_eq!(
            used.nominal_electric_draw_w(),
            Some(half_base),
            "a restore replaces the base: the pre-restore step's base must \
             not survive"
        );
        assert_eq!(
            used.telemetry().get(tk::SHR),
            Some(half_shr),
            "a restore replaces the shr too: the pre-restore step's value \
             must not survive beside the replaced base"
        );
    }

    /// The `pf = 0.0` sentinel is a reactive-only switch.
    /// The scenario: a unit sidecar carrying the pump row's real
    /// side with the sentinel (zp 0.72, ip -0.98, pp 1.26, pf 0.0) is
    /// accepted by validate_zip_sums (the real sum is 1.0; the reactive
    /// sum is unconstrained when pf = 0). At 0.5 pu the compressor follows
    /// the sidecar row as fitted (0.72 x 0.25 - 0.98 x 0.5 + 1.26 = 0.95)
    /// and the indoor blower follows the physical fan row (0.26 x 0.25 +
    /// 0.9 x 0.5 - 0.16 = 0.355); at the parent the sentinel's
    /// constant-power substitution flattened the blower to 1.0 while the
    /// unit's resolved_zip still declared a governing real response. The
    /// whole unit's Q is exactly zero: the sentinel's own meaning.
    #[test]
    fn pf_zero_sentinel_is_reactive_only_and_keeps_the_blower_row() {
        let mut cfg = ac_config_with(|typed| {
            typed.startup_cd = None;
        });
        cfg.zip = Some(hares_physics::zip::ZipLoad {
            zp: 0.72,
            ip: -0.98,
            pp: 1.26,
            zq: 0.0,
            iq: 0.0,
            pq: 0.0,
            pf: 0.0,
            v0: 1.0,
        });
        let environment = env_at_second(27.0, 35.0, 0);

        let run = |voltage_pu: f64| -> AirConditioner {
            let mut env_run = env_at_second(27.0, 35.0, 0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.update_control(&env_run);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq
        };
        let nominal_unit = run(1.0);
        let sag_unit = run(0.5);
        let compressor_n = nominal_unit.telemetry().get(tk::COMPRESSOR_KW).unwrap();
        let fan_n = nominal_unit.telemetry().get(tk::FAN_KW).unwrap();
        assert!(compressor_n > 0.0, "fixture: the compressor must run");
        assert!(
            fan_n > 0.0,
            "fixture: the blower must draw: it is the witness's component"
        );

        // The sidecar row as fitted at 0.5 pu: the compressor's multiplier.
        let m_sidecar: f64 = 0.72 * 0.25 - 0.98 * 0.5 + 1.26;
        assert!((m_sidecar - 0.95).abs() < 1e-12, "hand: {m_sidecar}");
        // The physical fan row as fitted at 0.5 pu: the blower's multiplier.
        let m_fan: f64 = 0.26 * 0.25 + 0.9 * 0.5 - 0.16;
        assert!((m_fan - 0.355).abs() < 1e-12, "hand: {m_fan}");

        let compressor_half = sag_unit.telemetry().get(tk::COMPRESSOR_KW).unwrap();
        assert!(
            (compressor_half - compressor_n * m_sidecar).abs() < 1e-9,
            "the compressor must follow the sidecar row ({compressor_n} x \
             {m_sidecar}), got {compressor_half}"
        );
        let fan_half = sag_unit.telemetry().get(tk::FAN_KW).unwrap();
        assert!(
            (fan_half - fan_n * m_fan).abs() < 1e-9,
            "the blower's real response must evaluate the physical fan row \
             ({fan_n} x {m_fan}), got {fan_half}; the sentinel's \
             constant-power substitution flattens it to 1.0"
        );
        let q = sag_unit.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        assert!(
            q == 0.0,
            "the sentinel zeroes the whole unit's reactive power, got {q}"
        );
    }

    #[test]
    fn central_four_speed_variable_speed_interpolates_stage_ladder() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.20, 0.25, 0.30, 0.35]);
            typed.stage_shrs = Some(vec![0.75, 0.75, 0.75, 0.75]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        // The load fraction 0.5 exactly: (24.23 - 23.98)/0.5, an exact match
        // for the ladder's second stage (half of the 8 000 W max). The
        // capacity arrives as the solver's IdealCapacity signal: the ideal
        // path's delivery is this step's solved capacity, never the raw
        // thermostat duty (OCHRE HVAC.py:424, h_desired should be equal to
        // self.delivered_heat).
        let environment = env(24.23, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        // The neutral biquadratic: the capacity ratio is 1.0 at every
        // condition, so the driven capacity's load fraction is exact.
        eq.core.hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 4];
        eq.update_control(&environment);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -3_000.0,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(0.0);

        // 3000 W net sensible falls in the bracket sourced from the second
        // 4000 W stage of the [2,4,6,8] kW ladder.
        assert_eq!(eq.core.hvac.runtime.last_speed_index, 1);
        let speed_frac = eq.core.hvac.runtime.last_speed_frac;
        assert!(
            speed_frac > 0.0 && speed_frac < 1.0,
            "the request must interpolate inside stage 1's bracket, got {speed_frac}"
        );
        assert!(
            compressor_w > 0.0,
            "the second stage match must energize the compressor, got compressor_w={compressor_w}"
        );
        assert!(
            (rtf - 1.0).abs() < 1e-9,
            "an exact variable-speed stage match must run continuously, got runtime_fraction={rtf}"
        );
    }

    /// The cooling step itself applies the resolved Stage 0 PLF curve. A
    /// variable-speed bypass around `part_load_factor_for_stage` would produce
    /// 300 W here instead of the curve-corrected draw.
    #[test]
    fn variable_speed_cooling_applies_stage_zero_plf_to_compressor_draw() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.20; 4]);
            typed.stage_shrs = Some(vec![0.75; 4]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.capacity_biquadratic_coeffs =
                Some("[[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
            typed.eir_biquadratic_coeffs =
                Some("[[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
            typed.eir_plr_coefficients = Some(
                "[[0.100754583,-0.131544809,1.030916234],[1,0,0],[1,0,0],[1,0,0]]".to_string(),
            );
            typed.plf_min = Some(0.48015);
        });
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &environment).unwrap();
        core.operating_mode = OperatingMode::Cooling;
        core.use_ideal = true;
        // Pick the net-sensible request that lands Stage 0 cycling at PLR 0.75.
        let stages = independent_ideal_stages(&environment, &core);
        let stage0 = stages[0];
        let target_net_w = 0.75 * stage0.capacity_w * stage0.shr;
        core.ideal_capacity_w = -target_net_w;
        core.hvac.runtime.duty_cycle = 1.0;
        core.hvac.runtime.last_speed_index = 0;
        core.hvac.runtime.last_speed_frac = 0.0;

        let perf = core.calculate_performance(&environment, 15.0).unwrap();

        let expected_plf = 0.581986357875;
        assert!((core.hvac.runtime.plf_state - expected_plf).abs() < 1e-12);
        let expected_compressor_w = 1_500.0 * 0.20 / expected_plf;
        assert!(
            (perf.compressor_w - expected_compressor_w).abs() < 1e-6,
            "Stage 0 PLR=0.75 must divide EIR by the resolved PLF: expected {:.6} W, got {:.6} W",
            expected_compressor_w,
            perf.compressor_w
        );
    }

    /// After ideal-capacity reselection, the cooling curves blend by the
    /// RESELECTED `variable_selection.speed_frac`, not the stale
    /// pre-reselection weight: a 5 kW solve on a 4-speed ladder lands at
    /// speed_index 1 with speed_frac 0.5 and must read the midpoint of the
    /// stage-1 and stage-2 EIR curves (the capacity curves are identity, so
    /// the blend is observable in the compressor draw alone).
    #[test]
    fn variable_speed_cooling_reselection_blends_curves_by_reselected_frac() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.20, 0.25, 0.30, 0.35]);
            typed.stage_shrs = Some(vec![0.75, 0.75, 0.75, 0.75]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(26.0, 0.010, 19.0, 35.0);

        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &environment).unwrap();
        // Capacity curves identity; stage 1 EIR curve 1.0, stage 2 EIR curve
        // 3.0: the blended EIR ratio at speed_index 1 / speed_frac 0.5 is
        // 2.0, while the low-stage-only read (the stale-frac bug) is 1.0.
        core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [3.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        core.operating_mode = OperatingMode::Cooling;
        core.use_ideal = true;
        // Choose the bracket-1/2 midpoint net-sensible delivery so the exact
        // solver lands at speed_index 1 / speed_frac 0.5.
        let stages = independent_ideal_stages(&environment, &core);
        let low = stages[1];
        let high = stages[2];
        let f = 0.5;
        let blended_capacity_w = (1.0 - f) * low.capacity_w + f * high.capacity_w;
        let blended_shr = (1.0 - f) * low.shr + f * high.shr;
        let blended_fan_w = (1.0 - f) * low.blower_fan_w + f * high.blower_fan_w;
        core.ideal_capacity_w =
            -independent_delivery_w(blended_capacity_w, blended_shr, 0.0, blended_fan_w);
        core.hvac.runtime.duty_cycle = 1.0;
        core.hvac.runtime.last_speed_index = 0;
        core.hvac.runtime.last_speed_frac = 0.0;

        let perf = core.calculate_performance(&environment, 15.0).unwrap();

        // Reselection lands at speed_index 1 / speed_frac 0.5: stage EIR
        // 0.25*0.5 + 0.30*0.5 = 0.275 and blended EIR curve ratio
        // 1.0*0.5 + 3.0*0.5 = 2.0 give total_capacity * 0.55 W of draw at
        // PLR 1.0.
        assert_eq!(core.hvac.runtime.last_speed_index, 1);
        assert!((core.hvac.runtime.last_speed_frac - 0.5).abs() < 1e-12);
        let delivered_total_w = perf.sensible_cooling_w + perf.latent_cooling_w;
        assert!(
            (perf.compressor_w - delivered_total_w * 0.55).abs() < 1e-6,
            "the reselected bracket must blend the EIR curve to total*0.55 W of draw; got {:.3} W for total {:.3} W",
            perf.compressor_w,
            delivered_total_w
        );
        assert_eq!(
            core.hvac.take_biquadratic_clamp_count(),
            0,
            "the four populated per-stage pairs must cover every evaluated curve index"
        );
    }

    /// Ideal-capacity reselection must preserve the solver's requested delivery
    /// with the shipped ASHP cooling Variable curves, whose capacity and EIR
    /// rows differ across the four stages.
    #[test]
    fn variable_speed_cooling_reselection_delivers_solver_requested_capacity() {
        let cfg = variable_speed_ashp_cooling_config();
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let net_sensible_w = ports
            .thermal
            .iter()
            .find(|thermal| thermal.zone == ZoneId(1))
            .map(|thermal| thermal.sensible_gain_w)
            .unwrap_or(f64::NAN);
        assert!(
            (net_sensible_w - (-5_000.0)).abs() < 1e-6,
            "ideal-capacity net sensible delivery must equal the 5000 W solver request after curve reselection; got {net_sensible_w:.6} W"
        );
    }

    /// `CoolingCore::init` must reject mismatched per-stage `eir_plr_coefficients`
    /// while accepting a 1-triple broadcast or an exact stage-count match.
    #[test]
    fn cooling_init_validates_eir_plr_curve_count() {
        let build_cfg = |eir_plr: &str| {
            ac_config_with(|typed| {
                typed.number_of_speeds = 4;
                typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
                typed.stage_eirs = Some(vec![0.20; 4]);
                typed.stage_shrs = Some(vec![0.75; 4]);
                typed.eir_plr_coefficients = Some(eir_plr.to_string());
            })
        };
        let environment = env(26.0, 0.010, 19.0, 35.0);

        let bad_cfg = build_cfg("[[0.7,0.3,0.0],[0.8,0.2,0.0]]");
        let mut core = CoolingCore::new(bad_cfg.clone(), false);
        let err = core
            .init(&bad_cfg, &environment)
            .expect_err("2 eir_plr triples on a 4-speed AC must fail");
        assert!(
            err.to_string().contains("eir_plr_coefficients"),
            "error must name eir_plr_coefficients; got: {err}"
        );

        let broadcast_cfg = build_cfg("[[0.75,0.25,0.0]]");
        let mut core_b = CoolingCore::new(broadcast_cfg.clone(), false);
        core_b
            .init(&broadcast_cfg, &environment)
            .expect("1-triple eir_plr broadcast must succeed");

        let exact_cfg = build_cfg("[[0.75,0.25,0.0],[1,0,0],[1,0,0],[1,0,0]]");
        let mut core_e = CoolingCore::new(exact_cfg.clone(), false);
        core_e
            .init(&exact_cfg, &environment)
            .expect("4-triple eir_plr exact match must succeed");
    }

    /// When `startup_cd > 0` on a cold start and an ideal variable-speed
    /// cooling request exceeds `ideal_ceiling`, startup degradation must apply
    /// after clamping to `ideal_ceiling` so delivered cooling is degraded below
    /// `ideal_ceiling`.
    #[test]
    fn variable_speed_ideal_cooling_applies_startup_degradation_after_ceiling_clamp() {
        let startup_cd = 0.25_f64;
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.20; 4]);
            typed.stage_shrs = Some(vec![0.75; 4]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(startup_cd);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.capacity_biquadratic_coeffs =
                Some("[[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
            typed.eir_biquadratic_coeffs =
                Some("[[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
        });
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let mut core = CoolingCore::new(cfg.clone(), false);
        core.hvac.config.equipment_type = HvacEquipmentType::MiniSplitCool;
        core.init(&cfg, &environment).unwrap();
        core.operating_mode = OperatingMode::Cooling;
        core.use_ideal = true;
        // Request 30_000 W (> 8_000 W ceiling) on a 1-min cold start.
        core.ideal_capacity_w = -30_000.0;
        core.hvac.runtime.duty_cycle = 1.0;

        let perf = core.calculate_performance(&environment, 1.0).unwrap();

        let ideal_ceiling = 8_000.0;
        let t_full = 20.0 * startup_cd + 0.4;
        let expected_mult =
            (-1.025_f64 * (-3.799_36_f64 * 0.5 / t_full).exp() + 1.025).clamp(0.0, 1.0);
        assert!(expected_mult < 1.0, "cold start must degrade capacity");
        let expected_w = ideal_ceiling * expected_mult;
        let delivered_w = perf.sensible_cooling_w + perf.latent_cooling_w;
        assert!(
            delivered_w < ideal_ceiling,
            "cold-start cooling ({delivered_w:.2} W) must be degraded below ceiling ({ideal_ceiling:.2} W)"
        );
        assert!(
            (delivered_w - expected_w).abs() < 1.0,
            "expected ideal_ceiling * startup_multiplier = {expected_w:.2} W, got {delivered_w:.2} W"
        );

        // The ramp scales delivery after the intensive coil evaluation. Once
        // the same request runs at a later startup point, capacity recovers
        // while every coil diagnostic remains unchanged.
        let starting_adp_c = core.last_adp_c;
        let starting_bypass_factor = core.last_bypass_factor;
        let mut later_environment = environment.clone();
        later_environment.time_res = ChronoDuration::minutes(20);
        let later = core
            .calculate_performance(&later_environment, 20.0)
            .unwrap();
        let later_delivered_w = later.sensible_cooling_w + later.latent_cooling_w;
        assert!(
            later_delivered_w > delivered_w,
            "the later startup point must recover capacity: {later_delivered_w} W vs \
             {delivered_w} W"
        );
        assert_eq!(later.shr, perf.shr);
        assert_eq!(later.supply_temp_c, perf.supply_temp_c);
        assert_eq!(core.last_adp_c, starting_adp_c);
        assert_eq!(core.last_bypass_factor, starting_bypass_factor);
    }

    /// Ideal-capacity reselection brackets the request against every stage's
    /// curve-corrected capacity, not against the nominal ladder scaled by
    /// whichever curve happened to be selected before the solver request.
    #[test]
    fn variable_speed_cooling_reselection_uses_curve_corrected_capacity_bracket() {
        let cfg = variable_speed_ashp_cooling_config();
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let curve_capacities_w = ashp_curve_capacities_w(&cfg, &environment);
        let request_w = 3_900.0;

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Expected bracket from the independently derived curve-corrected
        // stage ladder and exact N(f) = request_w bracket root.
        let stages = independent_ideal_stages(&environment, &eq.core);
        let expected = (0..stages.len() - 1)
            .find_map(|low| {
                independent_unfanned_variable_root(stages[low], stages[low + 1], request_w)
                    .map(|frac| (low, frac))
            })
            .expect("the request must root inside one curve-corrected bracket");
        let (low, expected_frac) = expected;
        assert!(
            curve_capacities_w.len() == stages.len(),
            "the independent ladder must cover every configured stage"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -request_w,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let actual_index = eq.telemetry().get(tk::SPEED_INDEX).unwrap() as usize;
        let actual_frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap();
        assert!(
            actual_index == low && (actual_frac - expected_frac).abs() < 1e-9,
            "the operating bracket must come from the exact curve-corrected net-sensible \
             root: expected stage {low} at fraction {expected_frac}, \
             got stage {actual_index} at fraction {actual_frac}"
        );
    }

    /// MaxCapacityFraction clips the request before variable-speed bracketing,
    /// so the unit's EIR operating point and reported speed describe the
    /// capacity it actually delivers rather than the uncapped solver request.
    #[test]
    fn variable_speed_capacity_limit_selects_the_capped_request_bracket() {
        let cfg = variable_speed_ashp_cooling_config();
        let environment = env(26.0, 0.010, 19.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let stages = independent_ideal_stages(&environment, &eq.core);
        let max_stage_capacity_w = stages
            .iter()
            .map(|stage| stage.capacity_w)
            .fold(0.0_f64, f64::max);
        let capped_capacity_w = max_stage_capacity_w * 0.5;
        let expected_index = stages
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| {
                let net_a = independent_delivery_w(capped_capacity_w, a.shr, 0.0, a.blower_fan_w);
                let net_b = independent_delivery_w(capped_capacity_w, b.shr, 0.0, b.blower_fan_w);
                net_a.total_cmp(&net_b)
            })
            .map(|(index, _)| index)
            .unwrap();

        eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
            .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -7_900.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let delivered_w = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0)
            + eq.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0);
        assert!(
            (delivered_w - capped_capacity_w).abs() < 1e-6,
            "delivery must honor the capacity limit: expected {capped_capacity_w:.6} W; got {delivered_w:.6} W"
        );
        let actual_index = eq.telemetry().get(tk::SPEED_INDEX).unwrap() as usize;
        let actual_frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap();
        assert!(
            actual_index == expected_index && actual_frac == 0.0,
            "the bracket must describe the capped plateau: expected stage {expected_index} \
             at fraction 0.0, got stage {actual_index} at fraction {actual_frac}"
        );
    }

    /// The solver request remains subject to the unit's curve-corrected maximum
    /// at current conditions. The shipped highest-stage ASHP curve is below
    /// identity on this hot day, so a 7.9 kW request must clip below the 8 kW
    /// nameplate rating rather than deliver capacity the coil does not have.
    #[test]
    fn variable_speed_ideal_delivery_respects_curve_corrected_maximum_capacity() {
        let cfg = variable_speed_ashp_cooling_config();
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let entering_wb_c = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
            26.0,
            0.010,
            environment.weather.pressure_pa(),
        );
        let max_capacity_ratio = hares_physics::biquadratic::biquadratic(
            &[
                0.917789168,
                -0.006032257,
                0.001363272,
                0.005325741,
                -0.00005658,
                -0.000638578,
            ],
            entering_wb_c,
            35.0,
        );
        let expected_max_w = 8_000.0 * max_capacity_ratio;
        assert!(
            expected_max_w > 0.0 && expected_max_w < 7_900.0,
            "the fixture must put the solver request above the curve-corrected maximum; got {expected_max_w} W"
        );

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -7_900.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let delivered_w = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0)
            + eq.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0);
        assert!(
            (delivered_w - expected_max_w).abs() < 1e-6,
            "ideal delivery must clip to the curve-corrected maximum {expected_max_w:.6} W; got {delivered_w:.6} W"
        );
    }

    /// Fan heat raises the entering wet-bulb temperature and therefore lowers
    /// the ASHP's curve-corrected ceiling on a hot day. The maximum must use
    /// those fan-adjusted entering conditions rather than the zone air alone.
    #[test]
    fn variable_speed_ideal_maximum_includes_fan_heat_in_entering_conditions() {
        let mut typed = variable_speed_ashp_cooling_config()
            .typed::<CentralAirConditionerConfig>()
            .unwrap();
        typed.fan_power_w = Some(300.0);
        let cfg =
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed)
                .unwrap();
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let max_flow_m3_s = 8_000.0 * crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W;
        let air_density_kg_m3 = hares_physics::air_properties::moist_air_density_kg_m3(
            environment.weather.pressure_pa(),
            26.0,
            0.010,
        );
        let entering_db_c = 26.0
            + 300.0
                / (max_flow_m3_s
                    * air_density_kg_m3
                    * hares_physics::psychrometrics::SPECIFIC_HEAT_DRY_AIR_KJ_KG_K
                    * 1_000.0);
        let entering_wb_c = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
            entering_db_c,
            0.010,
            environment.weather.pressure_pa(),
        );
        let expected_max_w = 8_000.0
            * hares_physics::biquadratic::biquadratic(
                &[
                    0.917789168,
                    -0.006032257,
                    0.001363272,
                    0.005325741,
                    -0.00005658,
                    -0.000638578,
                ],
                entering_wb_c,
                35.0,
            );
        assert!(
            expected_max_w > 0.0 && expected_max_w < 7_900.0,
            "the request must exceed the fan-corrected maximum; got {expected_max_w} W"
        );

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -7_900.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let delivered_w = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0)
            + eq.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0);
        assert!(
            (delivered_w - expected_max_w).abs() < 1e-6,
            "the maximum must include fan heat: expected {expected_max_w:.6} W; got {delivered_w:.6} W"
        );
    }

    /// The ideal path delivers the solver's exact net sensible request even
    /// when per-stage capacity multipliers vary steeply across the selected
    /// bracket: here stages 1 and 2 have corrected capacities `2000 W` and
    /// `9000 W` at `SHR = 0.75`, so a `5000 W` net sensible request solves at
    /// `f = 2/3` (`6666.7 W` total) and delivers `5000 W` sensible rather than
    /// capping at a lower blended curve estimate.
    #[test]
    fn variable_speed_ideal_delivery_is_not_capped_by_the_selected_bracket_capacity() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.25; 4]);
            typed.stage_shrs = Some(vec![0.75; 4]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(26.0, 0.010, 19.0, 35.0);

        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &environment).unwrap();
        core.hvac.config.biquadratic_coeffs = vec![
            [0.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [0.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        core.operating_mode = OperatingMode::Cooling;
        core.use_ideal = true;
        core.ideal_capacity_w = -5_000.0;
        core.hvac.runtime.duty_cycle = 1.0;
        core.hvac.runtime.last_speed_index = 0;
        core.hvac.runtime.last_speed_frac = 0.0;

        let perf = core.calculate_performance(&environment, 15.0).unwrap();

        let total_w = perf.sensible_cooling_w + perf.latent_cooling_w;
        assert!(
            (perf.sensible_cooling_w - 5_000.0).abs() < 1e-6,
            "the ideal path must deliver the 5000 W net sensible request despite the \
             bracket undershoot; got {:.6} W sensible ({total_w:.6} W total)",
            perf.sensible_cooling_w
        );
        assert!(
            total_w > 5_000.0,
            "a sub-unity coil SHR requires more total capacity than net sensible"
        );
    }

    /// The starved ideal step's fallback, pinned at both fine and coarse
    /// timesteps: an ideal Cooling step with no solved capacity arriving
    /// runs full duty (1.0 for every speed mode), so the step delivers the
    /// selected stage's full-load capacity unmetered to the zone's need; the
    /// health count records the starvation beside it. The delivery is the
    /// unmetered fallback the count makes visible, never nothing.
    #[test]
    fn a_starved_ideal_step_delivers_full_duty_and_the_count_records_it() {
        let cfg = ac_config_with(|typed| {
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        for dt_s in [60u64, 900u64] {
            let mut environment = env(27.0, 0.010, 18.0, 35.0);
            environment.time_res = ChronoDuration::seconds(dt_s as i64);

            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            assert_eq!(
                eq.update_control(&environment),
                OperatingMode::Cooling,
                "{dt_s} s: the zone is past the cooling setpoint: the thermostat calls"
            );

            // No IdealCapacity this step: the solve never reached the unit.
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(dt_s), &mut ports)
                .unwrap();

            let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(f64::NAN);
            assert!(
                (rtf - 1.0).abs() < 1e-9,
                "{dt_s} s: the starved ideal step runs full duty, not nothing: \
                 runtime_fraction {rtf}"
            );
            assert!(
                ports.electrical.net_active_w() > 0.0,
                "{dt_s} s: the fallback draws the unit's full rated power, got {} W",
                ports.electrical.net_active_w()
            );
            let counts = eq.take_health_counts();
            assert_eq!(
                counts.ideal_capacity_unsolved_steps, 1,
                "{dt_s} s: the starvation is counted, never silent"
            );

            // The next step's solve arrives: the delivery is the solved
            // capacity's share and nothing is counted.
            eq.update_control(&environment);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -2_000.0,
                degraded: false,
            })
            .unwrap();
            ports.zero();
            eq.step(&environment, Duration::from_secs(dt_s), &mut ports)
                .unwrap();
            let solved_rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(f64::NAN);
            assert!(
                solved_rtf < 0.5,
                "{dt_s} s: the solved capacity's share is well under the full duty, got \
                 runtime_fraction {solved_rtf}"
            );
            assert_eq!(
                eq.take_health_counts().ideal_capacity_unsolved_steps,
                0,
                "{dt_s} s: a solved step is not a starvation"
            );
        }
    }

    /// A zero-second event covers no step: the duration names the steps the
    /// event sheds, and zero names none. The signal is legal (a finite
    /// duration of at least zero), so it arrives as an event already over
    /// rather than as a one-step shed of the step it lands in.
    #[test]
    fn a_zero_second_dr_event_sheds_no_step() {
        let cfg = ac_config_with(|typed| {
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        let mut environment = env(27.0, 0.010, 18.0, 35.0);
        environment.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(0.0),
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&environment),
            OperatingMode::Cooling,
            "the zone is past the cooling setpoint and the zero-second event \
             is over on arrival: the unit must call"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();
        let compressor = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(f64::NAN);
        assert!(
            compressor > 0.0,
            "a zero-second event must not shed the step it lands in: the \
             cooling call delivers, got {compressor} kW"
        );
    }

    /// An idle-resolved cooling step does not starve the next step's solve:
    /// the control pass re-derives the thermostat's call from its latch, so
    /// the mode the solver's gate reads is Cooling, never the Standby the
    /// step published. The idle resolution is the step's publication, not
    /// the solver's input.
    #[test]
    fn a_step_that_published_standby_still_requests_the_next_solve() {
        let cfg = ac_config_with(|typed| {
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        let mut environment = env(27.0, 0.010, 18.0, 35.0);
        environment.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        assert_eq!(
            eq.update_control(&environment),
            OperatingMode::Cooling,
            "fixture: the thermostat calls for cooling"
        );
        // A zero load fraction zeroes the step's delivery, so the step's
        // publication resolves the active mode to Standby.
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(
            eq.telemetry().get(tk::OPERATING_MODE),
            Some(OperatingMode::Standby.as_code()),
            "fixture: the zero-delivery step publishes Standby"
        );

        // The next control pass re-derives the call: the solver sees
        // Cooling and requests the target, so the idle resolution cannot
        // starve a later solve.
        assert_eq!(
            eq.update_control(&environment),
            OperatingMode::Cooling,
            "the thermostat's latch still calls after the idle step"
        );
        assert!(
            eq.ideal_target().is_some(),
            "the solve runs for the latched call the step published Standby for"
        );
    }

    /// A forced-off control pass does not starve the step's solve: the
    /// shed's forced-off branch returns before the thermostat re-reads, so
    /// the pass publishes Off while the call stands, and the solver's gate
    /// reads the latch, not the publication. A signal landing at the
    /// dispatch (the operator's cancel) re-derives Cooling, and the step
    /// delivers the solve's capacity, never the raw duty the solve never
    /// saw.
    #[test]
    fn a_dispatch_time_cancel_after_a_forced_off_pass_delivers_the_solved_capacity() {
        let cfg = ac_config_with(|typed| {
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        // The coarse timestep puts the unit on the ideal path.
        let mut environment = env(27.0, 0.010, 18.0, 35.0);
        environment.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // The event's shed forces the first control pass off before the
        // thermostat re-reads: the publication is Off, the latch still
        // calls.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(900.0),
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&environment),
            OperatingMode::Off,
            "fixture: the event's shed forces the first control pass off"
        );
        assert!(
            eq.ideal_target().is_some(),
            "the solve runs for the latched call the forced-off pass \
             published Off for"
        );
        // The solver's request reaches the unit with the dispatch's
        // signals (the solver-feedback actor queues it at Step 1f).
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -2_000.0,
            degraded: false,
        })
        .unwrap();
        // The operator rescinds the shed at the dispatch: the second
        // control pass re-derives Cooling and the step dispatches the
        // call.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Normal,
            duration_s: Some(900.0),
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&environment),
            OperatingMode::Cooling,
            "the cancel re-derives the thermostat's call at the dispatch"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(f64::NAN);
        assert!(
            rtf < 1.0,
            "the dispatched call delivers the solve's capacity, never the \
             raw duty: the starved arm runs the full duty at 1.0, got \
             runtime_fraction {rtf}"
        );
        assert_eq!(
            eq.take_health_counts().ideal_capacity_unsolved_steps,
            0,
            "the solve reached the unit: the dispatched call is not a \
             starvation"
        );
    }

    /// The event's LAST named step keeps the event's dispatch level: a
    /// partial shed (High, load fraction 0.8) over two named steps
    /// delivers the same reduced draw on both. The timer advances after
    /// the step's dispatch, so the level's end is the release, never the
    /// last step's own interval reverting mid-dispatch.
    #[test]
    fn the_last_named_dr_step_keeps_the_events_dispatch_level() {
        let cfg = ac_config_with(|typed| {
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        let mut environment = env(27.0, 0.010, 18.0, 35.0);
        environment.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(1800.0),
        })
        .unwrap();

        let mut delivered = Vec::new();
        for step in 0..2 {
            assert_eq!(
                eq.update_control(&environment),
                OperatingMode::Cooling,
                "step {step}: the zone is past the DR-adjusted setpoint"
            );
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -4_000.0,
                degraded: false,
            })
            .unwrap();
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(900), &mut ports)
                .unwrap();
            delivered.push(eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(f64::NAN));
        }

        assert!(delivered[0] > 0.0, "fixture: the driven capacity runs");

        // The event's 0.8 load fraction must be load-bearing: an identical
        // unit without the event runs the same first step and delivers the
        // unshed level. The two steps share every input but the multiplier,
        // so the event step is the single product `0.8 * unshed` (one f64
        // multiplication on each side, commutative and therefore exact).
        let mut baseline = AirConditioner::new(cfg.clone());
        baseline.init(&cfg, &environment).unwrap();
        baseline.update_control(&environment);
        baseline
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -4_000.0,
                degraded: false,
            })
            .unwrap();
        let mut baseline_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        baseline
            .step(&environment, Duration::from_secs(900), &mut baseline_ports)
            .unwrap();
        let unshed = baseline
            .telemetry()
            .get(tk::COMPRESSOR_KW)
            .unwrap_or(f64::NAN);
        assert!(unshed > 0.0, "fixture: the unshed capacity runs");
        assert_eq!(
            delivered[0],
            0.8 * unshed,
            "the High event's 0.8 load fraction must scale the unshed step: \
             {} kW against the unshed {} kW",
            delivered[0],
            unshed
        );
        assert!(
            (delivered[1] - delivered[0]).abs() < 1e-9,
            "the event's second named step keeps the 0.8 level: {} kW against \
             the first step's {} kW",
            delivered[1],
            delivered[0]
        );
    }

    #[test]
    fn typed_two_speed_ac_derives_two_speed_plf_cd_startup_cd_is_zero() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.startup_cd = None;
        });
        let env = env(28.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();

        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedSetpoint
        );
        // PLF Cd = 0.11 (two-speed derived), matching AHRI 210/240.
        assert!(
            (eq.core.hvac.runtime.plf_cooling_degradation_coeff - 0.11).abs() < 1e-9,
            "two-speed typed cooling must derive PLF Cd=0.11, got {}",
            eq.core.hvac.runtime.plf_cooling_degradation_coeff
        );
        // startup.c_d = 0.0 (DEFAULT_STARTUP_CD), matching OCHRE HVAC.py:765.
        assert!(
            eq.core.hvac.runtime.startup.c_d.abs() < 1e-9,
            "two-speed typed cooling startup Cd must be 0.0 (DEFAULT_STARTUP_CD), got {}",
            eq.core.hvac.runtime.startup.c_d
        );
    }

    /// A default-constructed single-speed central AC (no explicit startup_cd)
    /// must have `startup_cd = 0.0`, matching OCHRE's opt-in startup degradation.
    /// The PLF cycling degradation coefficient is derived from SEER.
    #[test]
    fn default_central_ac_startup_cd_is_zero() {
        let cfg = ac_config_with(|typed| {
            typed.startup_cd = None;
        });
        let env = env(28.0, 0.010, 18.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();

        assert!(
            eq.core.hvac.runtime.startup.c_d.abs() < 1e-9,
            "default-constructed single-speed AC must have startup_cd = 0.0, got {}",
            eq.core.hvac.runtime.startup.c_d
        );
        // PLF Cd must be SEER-derived (not zero): SEER 16 → Cd = 0.07.
        assert!(
            eq.core.hvac.runtime.plf_cooling_degradation_coeff > 0.0,
            "PLF Cd must be non-zero for single-speed AC, got {}",
            eq.core.hvac.runtime.plf_cooling_degradation_coeff
        );
    }

    /// Explicit startup_cd must set startup.c_d only, NOT
    /// plf_cooling_degradation_coeff. Regression test for the conflation bug
    /// where derived_cooling_startup_cd() leaked user startup_cd into PLF Cd.
    #[test]
    fn central_ac_explicit_startup_cd_does_not_affect_plf_cd() {
        let explicit_cd = 0.15;
        let cfg = ac_config_with(|typed| {
            typed.startup_cd = Some(explicit_cd);
        });
        let env = env(28.0, 0.010, 18.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        // Default EIR=0.33 → SEER≈10.34 < 13 → PLF Cd = 0.20, NOT explicit_cd.
        assert!(
            (eq.core.hvac.runtime.plf_cooling_degradation_coeff - 0.20).abs() < 1e-9,
            "PLF Cd must be SEER-derived (0.20), not explicit startup_cd, got {}",
            eq.core.hvac.runtime.plf_cooling_degradation_coeff
        );
        // startup.c_d must be the explicit value.
        assert!(
            (eq.core.hvac.runtime.startup.c_d - explicit_cd).abs() < 1e-9,
            "startup.c_d must be explicit value {}, got {}",
            explicit_cd,
            eq.core.hvac.runtime.startup.c_d
        );
    }

    #[test]
    /// HP cooler startup ramp: SEER 14 → c_d=0.07, step 1 power < step 5 power.
    /// Winkler (2011) startup capacity ramp applies to HP equipment only,
    /// matching OCHRE's `"HP" in self.mode` guard (HVAC.py:977).
    fn hp_cooler_startup_ramp_reduces_first_step_capacity() {
        // SEER 14 → EIR = 3.412141633 / 14 ≈ 0.2437; c_d=0.07 gives t_full=1.8 min.
        // Step 1 fires at time_since_start=0.5 min (< t_full) → capacity multiplier < 1.
        // By step 5, time_since_start=4.5 min > t_full → multiplier = 1.0.
        let seer = 14.0_f64;
        let eir = 3.412_141_633_f64 / seer;
        let cfg = EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 8_000.0,
                eir,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
                fraction_load_served: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: crate::DuctConfig::default(),
                system_type: None,
                startup_cd: Some(0.07),
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        let environment = env(26.0, 0.010, 18.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        // Override equipment type to HP cooler so the startup ramp applies,
        // matching OCHRE's `"HP" in self.mode` gate.
        eq.core.hvac.config.equipment_type = HvacEquipmentType::AshpHeatPumpCooling;
        eq.init(&cfg, &environment).unwrap();

        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let kw_step1 = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        for _ in 1..5 {
            eq.update_control(&environment);
            let mut p = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(60), &mut p)
                .unwrap();
        }
        let kw_steady = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        assert!(
            kw_step1 > 0.0,
            "HP cooler must draw power on step 1; got {kw_step1}"
        );
        assert!(
            kw_step1 < kw_steady,
            "startup ramp must reduce step-1 kW below steady-state for HP cooler; step1={kw_step1:.4}, steady={kw_steady:.4}"
        );
    }

    #[test]
    fn transient_load_fraction_can_be_applied_before_update_control() {
        let cfg = ac_config();
        let environment = env(30.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        // The preparation pass runs before the control dispatch; the
        // transient LoadFraction the dispatch applies must survive into the
        // committing pass.
        eq.prepare_control(&environment);
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let kw = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert_eq!(
            kw, 0.0,
            "LoadFraction applied before update_control must still affect the current step"
        );

        let mut ports_next = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports_next)
            .unwrap();
        let kw_next = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(
            kw_next > 0.0,
            "transient LoadFraction must clear after one step; got {kw_next}"
        );
    }

    #[test]
    fn transient_dispatch_does_not_leak_past_a_failed_step() {
        let cfg = ac_config();
        let mut initial = env(30.0, 0.010, 18.0, 35.0);
        initial.time_res = ChronoDuration::seconds(900);
        let mut controlled = AirConditioner::new(cfg.clone());
        let mut reference = AirConditioner::new(cfg.clone());
        controlled.init(&cfg, &initial).unwrap();
        reference.init(&cfg, &initial).unwrap();

        let recovering_schedule = || ScheduleSource::TimeWindows {
            windows: vec![
                hares_types::TimeWindow::new(hares_types::DayFilter::Any, 0, 1, 24.0),
                hares_types::TimeWindow::new(hares_types::DayFilter::Any, 2, 3, 24.0),
            ],
            default: None,
            rng_state: None,
        };
        controlled.core.hvac.thermostat_fsm.cooling_setpoint_source = Some(recovering_schedule());
        reference.core.hvac.thermostat_fsm.cooling_setpoint_source = Some(recovering_schedule());

        controlled
            .apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        controlled
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -500.0,
                degraded: false,
            })
            .unwrap();
        let mut failed_env = initial.clone();
        failed_env.current_time += ChronoDuration::minutes(1);
        controlled.prepare_control(&failed_env);
        assert_eq!(controlled.update_control(&failed_env), OperatingMode::Off);
        controlled
            .step(&failed_env, Duration::from_secs(60), &mut cooling_ports())
            .expect_err("the absent schedule fails this step");

        let mut recovered_env = initial.clone();
        recovered_env.current_time += ChronoDuration::minutes(2);
        for eq in [&mut controlled, &mut reference] {
            eq.prepare_control(&recovered_env);
            eq.update_control(&recovered_env);
            eq.step(
                &recovered_env,
                Duration::from_secs(60),
                &mut cooling_ports(),
            )
            .unwrap();
        }

        let reference_kw = reference.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(reference_kw > 0.0);
        assert_eq!(
            controlled.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0),
            reference_kw,
            "one-step dispatch must not curtail the step after a failure"
        );
        assert_eq!(
            controlled.take_health_counts(),
            reference.take_health_counts(),
            "the recovered step must rebuild its solver-arrival state too"
        );
    }

    /// The `TwoSpeedTime` wrong-way check compares the current zone
    /// temperature against the previous step's, never against itself. A unit
    /// that commits the current temperature before selecting its speed can
    /// never see the wrong-way signal and stays stuck at low speed.
    #[test]
    fn two_speed_time_reads_the_previous_zone_temperature_before_committing() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.33, 0.33]);
            typed.stage_shrs = Some(vec![0.75, 0.75]);
        });
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env(30.0, 0.010, 19.0, 35.0)).unwrap();
        // The two-speed typed config derives `TwoSpeedSetpoint`; the wrong-way
        // check only runs in `TwoSpeedTime`.
        eq.core.hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedTime;
        eq.core.hvac.config.min_time_per_speed_s = 300.0;

        // First step: no previous temperature, so the cycle starts at low speed
        // and records the step's 30.0 C for the next comparison.
        let first_env = env(30.0, 0.010, 19.0, 35.0);
        eq.prepare_control(&first_env);
        eq.update_control(&first_env);
        assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
        assert_eq!(eq.core.hvac.runtime.prev_zone_temp_c, Some(30.0));
        eq.core.hvac.runtime.time_at_current_speed_s = eq.core.hvac.config.min_time_per_speed_s;

        // Second step: the zone warms while cooling, the wrong way. The
        // selector must read the first step's 30.0 C against this step's
        // 31.0 C, not compare 31.0 C with itself.
        let second_env = env(31.0, 0.010, 19.0, 35.0);
        eq.prepare_control(&second_env);
        eq.update_control(&second_env);
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, 1,
            "a rising zone during cooling after the dwell must escalate to high speed"
        );
        assert_eq!(eq.core.hvac.runtime.prev_zone_temp_c, Some(31.0));
    }

    /// `prepare_control` publishes the step's previewed thermostat call for the
    /// solver's pre-dispatch `ideal_target()` without committing any control
    /// state: no mode, speed stage, dwell timer, zone history, economizer
    /// damper, or deadband counter moves before the committing pass.
    #[test]
    fn prepare_control_previews_the_ideal_target_without_committing_control_state() {
        let cfg = ac_config_with(|typed| {
            typed.crankcase_heater_w = Some(0.0);
            typed.economizer = Some(economizer_config());
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.33, 0.33]);
            typed.stage_shrs = Some(vec![0.75, 0.75]);
            typed.speed_control_mode = Some(SpeedControlMode::TwoSpeedSetpoint);
        });
        let mut e = env_with_oa(28.0, 9.0, 0.005);
        e.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // The hot zone makes init seed the latch as Cooling; pin it to
        // Deadband so the preview is the only thing driving the ideal target.
        eq.core.hvac.thermostat_fsm.mode = ThermostatMode::Deadband;
        // A completed dwell on the low stage makes premature escalation to
        // the full-load high stage visible as both a stage and timer change.
        eq.core.hvac.config.min_time_per_speed_s = 300.0;
        eq.core.hvac.runtime.last_speed_index = 0;
        eq.core.hvac.runtime.last_speed_frac = 0.72;
        eq.core.hvac.runtime.time_at_current_speed_s = 300.0;
        eq.core.hvac.runtime.prev_zone_temp_c = Some(27.0);
        eq.core.damper_position_fraction = 0.75;
        eq.core.economizer_oa_flow_m3_s = 0.2;
        eq.core.economizer_free_cooling_w = 100.0;

        let mode_before = eq.core.hvac.thermostat_fsm.mode;
        let speed_before = eq.core.hvac.runtime.last_speed_index;
        let speed_frac_before = eq.core.hvac.runtime.last_speed_frac;
        let dwell_before = eq.core.hvac.runtime.time_at_current_speed_s;
        let prev_zone_before = eq.core.hvac.runtime.prev_zone_temp_c;
        let damper_before = eq.core.damper_position_fraction;
        let oa_flow_before = eq.core.economizer_oa_flow_m3_s;
        let credit_before = eq.core.economizer_free_cooling_w;

        eq.prepare_control(&e);

        assert_eq!(
            eq.core.preview_thermostat_mode,
            Some(ThermostatMode::Cooling),
            "preparation must preview the cooling call the commit would land on"
        );
        assert!(
            eq.ideal_target().is_some(),
            "the solver's ideal target must read the previewed call"
        );
        assert_eq!(
            eq.core.hvac.thermostat_fsm.mode, mode_before,
            "preparation must not commit the mode"
        );
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, speed_before,
            "preparation must not select a speed stage"
        );
        assert_eq!(
            eq.core.hvac.runtime.last_speed_frac, speed_frac_before,
            "preparation must not change the speed bracket"
        );
        assert_eq!(
            eq.core.hvac.runtime.time_at_current_speed_s, dwell_before,
            "preparation must not reset the dwell timer"
        );
        assert_eq!(
            eq.core.hvac.runtime.prev_zone_temp_c, prev_zone_before,
            "preparation must not record the zone temperature"
        );
        assert_eq!(
            eq.core.damper_position_fraction, damper_before,
            "preparation must not move the economizer damper"
        );
        assert_eq!(eq.core.economizer_oa_flow_m3_s, oa_flow_before);
        assert_eq!(eq.core.economizer_free_cooling_w, credit_before);

        assert_eq!(eq.update_control(&e), OperatingMode::Cooling);
        assert_eq!(eq.core.hvac.thermostat_fsm.mode, ThermostatMode::Cooling);
        assert_eq!(
            eq.core.preview_thermostat_mode, None,
            "the committing pass must consume the transient preview"
        );
    }

    /// The preparation preview shares the committing pass's decision without
    /// counting the cross-tier collision itself: the pair is counted exactly
    /// once per step, not once per control pass.
    #[test]
    fn prepare_control_then_commit_counts_a_cross_tier_collision_once() {
        let cfg = ac_config();
        let mut e = env(28.0, 0.010, 19.0, 35.0);
        e.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // An inverted schedule pair: the runtime collision the init's
        // static check cannot see.
        eq.core.hvac.thermostat_fsm.schedule_setpoints = Some(crate::hvac::ScheduleSetpoints {
            heating_c: Some(24.5),
            cooling_c: Some(24.0),
            ..Default::default()
        });

        eq.prepare_control(&e);
        assert_eq!(
            eq.core.hvac.thermostat_fsm.cross_tier_deadband_events, 0,
            "the preparation preview must not count the collision"
        );

        eq.update_control(&e);
        assert_eq!(
            eq.core.hvac.thermostat_fsm.cross_tier_deadband_events, 1,
            "the committing pass counts the collision exactly once"
        );
    }

    /// A forced-off or locked-out preparation pass neither reads the schedule
    /// nor leaves an earlier preview behind, while the committing pass lands
    /// off and resolves the shortcut schedule tier once (parking a broken
    /// source's error for `step()`).
    #[test]
    fn prepare_control_early_exits_skip_schedule_reads_and_clear_the_preview() {
        let normal = env(28.0, 0.010, 19.0, 35.0);
        let mut outage = normal.clone();
        outage.grid.main_energized_fraction = 0.0;
        let mut unavailable = normal.clone();
        unavailable.unavailable_periods.no_space_cooling = true;
        let mut oat_lockout = normal.clone();
        oat_lockout.weather.outdoor_temp_c = -30.0;

        let cases = [
            ("outage", outage, None),
            ("unavailable cooling period", unavailable, None),
            (
                "load shed",
                normal.clone(),
                Some(ControlSignal::DemandResponse {
                    level: DRLevel::GridEmergency,
                    duration_s: Some(900.0),
                }),
            ),
            (
                "forced off",
                normal.clone(),
                Some(ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                }),
            ),
            ("OAT lockout", oat_lockout, None),
        ];

        for (label, mut early_env, signal) in cases {
            let cfg = ac_config();
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &normal).unwrap();
            eq.prepare_control(&normal);
            assert_eq!(
                eq.core.preview_thermostat_mode,
                Some(ThermostatMode::Cooling),
                "{label}: fixture must establish a preview before the early exit"
            );
            eq.core.hvac.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
                data: std::sync::Arc::from(Vec::<f64>::new()),
                cursor: 0,
                boundary: BoundaryPolicy::Error,
            });
            early_env.current_time += ChronoDuration::seconds(60);
            if let Some(signal) = signal {
                eq.apply_control(&signal).unwrap();
            }

            eq.prepare_control(&early_env);
            assert_eq!(
                eq.core.preview_thermostat_mode, None,
                "{label}: the early exit must drop the earlier preview"
            );
            assert!(
                !eq.core.hvac.has_control_error(),
                "{label}: preparation must not read the broken schedule while off"
            );
            assert_eq!(
                eq.update_control(&early_env),
                OperatingMode::Off,
                "{label}: the committing pass must remain off"
            );
            assert!(
                eq.core.hvac.has_control_error(),
                "{label}: the committing shortcut resolves the current schedule tier and parks its read error for step()"
            );
        }
    }

    fn shared_source_cursor(source: &Option<ScheduleSource>) -> usize {
        match source {
            Some(ScheduleSource::Shared { cursor, .. }) => *cursor,
            other => panic!("expected a shared schedule source, got {other:?}"),
        }
    }

    /// A dispatch-time forced Off must clear the schedule pair resolved by
    /// preparation. A direct committing call after the release therefore reads
    /// the source again instead of treating the old marker as current.
    #[test]
    fn dispatch_time_forced_off_clears_prepared_schedule_before_the_next_commit() {
        let cases = [
            (
                "mode override",
                ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                },
                ControlSignal::ModeOverrideRelease,
            ),
            (
                "load shed",
                ControlSignal::DemandResponse {
                    level: DRLevel::GridEmergency,
                    duration_s: Some(900.0),
                },
                ControlSignal::DemandResponse {
                    level: DRLevel::Normal,
                    duration_s: None,
                },
            ),
        ];

        for (label, force_off, release) in cases {
            let cfg = ac_config();
            let e = env(28.0, 0.010, 19.0, 35.0);
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &e).unwrap();
            eq.core.hvac.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
                data: std::sync::Arc::from(vec![24.0, 24.0]),
                cursor: 0,
                boundary: BoundaryPolicy::Clamp,
            });
            eq.prepare_control(&e);
            assert_eq!(
                shared_source_cursor(&eq.core.hvac.thermostat_fsm.cooling_setpoint_source),
                1,
                "{label}: fixture must resolve the initial schedule"
            );

            eq.apply_control(&force_off).unwrap();
            assert_eq!(eq.update_control(&e), OperatingMode::Off);
            eq.apply_control(&release).unwrap();
            assert_eq!(eq.update_control(&e), OperatingMode::Cooling);
            assert_eq!(
                shared_source_cursor(&eq.core.hvac.thermostat_fsm.cooling_setpoint_source),
                2,
                "{label}: the forced-off commit must not leave a reusable marker"
            );
        }
    }

    /// A schedule read error in preparation fails the committing pass closed:
    /// it returns Off without re-reading the schedule or moving any control
    /// state, and `step()` surfaces the parked error.
    #[test]
    fn control_error_in_prepare_control_fails_the_commit_closed_and_surfaces_from_step() {
        let cfg = economizer_ac_config(|_| {});
        let mut e = env(28.0, 0.010, 19.0, 35.0);
        e.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Heating resolves but cooling errors: the pair is partial, so
        // preparation records the error and leaves its marker unset.
        eq.core.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![18.0, 18.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        eq.core.hvac.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(Vec::<f64>::new()),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });

        eq.prepare_control(&e);
        assert!(
            eq.core.hvac.has_control_error(),
            "preparation must park the cooling schedule read failure"
        );
        assert_eq!(
            shared_source_cursor(&eq.core.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "preparation reads the heating source once"
        );

        let mode_before = eq.core.hvac.thermostat_fsm.mode;
        let speed_before = eq.core.hvac.runtime.last_speed_index;
        let dwell_before = eq.core.hvac.runtime.time_at_current_speed_s;
        eq.core.hvac.runtime.prev_zone_temp_c = Some(27.0);
        eq.core.damper_position_fraction = 0.75;
        eq.core.economizer_oa_flow_m3_s = 0.2;
        eq.core.economizer_free_cooling_w = 100.0;

        assert_eq!(
            eq.update_control(&e),
            OperatingMode::Off,
            "a recorded preparation error must fail the commit closed"
        );
        assert_eq!(eq.core.operating_mode, OperatingMode::Off);
        assert_eq!(eq.core.hvac.runtime.duty_cycle, 0.0);
        assert_eq!(
            shared_source_cursor(&eq.core.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "update_control must not re-read the schedule after a failed preparation"
        );
        assert_eq!(eq.core.hvac.thermostat_fsm.mode, mode_before);
        assert_eq!(eq.core.hvac.runtime.last_speed_index, speed_before);
        assert_eq!(eq.core.hvac.runtime.time_at_current_speed_s, dwell_before);
        assert_eq!(eq.core.hvac.runtime.prev_zone_temp_c, Some(27.0));
        assert_eq!(eq.core.damper_position_fraction, 0.75);
        assert_eq!(eq.core.economizer_oa_flow_m3_s, 0.2);
        assert_eq!(eq.core.economizer_free_cooling_w, 100.0);

        let err = eq
            .step(&e, Duration::from_secs(900), &mut cooling_ports())
            .unwrap_err();
        assert!(
            err.to_string().contains("schedule source data is empty"),
            "step must surface the parked schedule error, got: {err}"
        );
    }

    /// The explicit cooling wrappers forward `Equipment::prepare_control` to
    /// their core and route `reset_stochastic_state` through the core so the
    /// transient preview is dropped across trait dispatch.
    #[test]
    fn cooling_wrappers_forward_prepare_control_and_clear_transient_preview() {
        let cfg = ac_config();
        let mut e = env(28.0, 0.010, 19.0, 35.0);
        e.time_res = ChronoDuration::seconds(900);
        let mut ac = AirConditioner::new(cfg.clone());
        ac.init(&cfg, &e).unwrap();
        ac.core.hvac.thermostat_fsm.mode = ThermostatMode::Deadband;
        Equipment::prepare_control(&mut ac, &e);
        assert_eq!(
            ac.core.preview_thermostat_mode,
            Some(ThermostatMode::Cooling),
            "AirConditioner must forward prepare_control to its core"
        );
        assert!(ac.ideal_target().is_some());
        Equipment::reset_stochastic_state(&mut ac);
        assert_eq!(
            ac.core.preview_thermostat_mode, None,
            "AirConditioner reset must drop the transient preview"
        );
        assert!(
            ac.ideal_target().is_none(),
            "reset must fall back to the committed Deadband latch"
        );
        Equipment::prepare_control(&mut ac, &e);
        assert_eq!(
            ac.core.preview_thermostat_mode,
            Some(ThermostatMode::Cooling)
        );
        ac.init(&cfg, &e).unwrap();
        assert_eq!(
            ac.core.preview_thermostat_mode, None,
            "successful reinitialization must drop the replaced run's preview"
        );

        let cfg = room_ac_config();
        let mut rac = RoomAC::new(cfg.clone());
        rac.init(&cfg, &e).unwrap();
        rac.core.hvac.thermostat_fsm.mode = ThermostatMode::Deadband;
        Equipment::prepare_control(&mut rac, &e);
        assert_eq!(
            rac.core.preview_thermostat_mode,
            Some(ThermostatMode::Cooling),
            "RoomAC must forward prepare_control to its core"
        );
        Equipment::reset_stochastic_state(&mut rac);
        assert_eq!(
            rac.core.preview_thermostat_mode, None,
            "RoomAC reset must drop the transient preview"
        );
        assert!(rac.ideal_target().is_none());
    }

    /// A checkpoint round trip clears the transient preparation state: the
    /// preview is not checkpointed and the restored unit resolves its own
    /// schedules, so the schema version stays put.
    #[test]
    fn checkpoint_round_trip_clears_the_transient_preparation_state() {
        assert_eq!(
            <AirConditioner as Equipment>::checkpoint_version(),
            super::AC_CHECKPOINT_VERSION,
            "the transient preview needs no checkpoint version bump"
        );
        let cfg = ac_config();
        let mut e = env(28.0, 0.010, 19.0, 35.0);
        e.time_res = ChronoDuration::seconds(900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.prepare_control(&e);
        assert_eq!(
            eq.core.preview_thermostat_mode,
            Some(ThermostatMode::Cooling)
        );
        let blob = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &e).unwrap();
        restored.core.hvac.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![24.0, 24.0]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        restored.prepare_control(&e);
        assert_eq!(
            restored.core.preview_thermostat_mode,
            Some(ThermostatMode::Cooling)
        );
        assert_eq!(
            shared_source_cursor(&restored.core.hvac.thermostat_fsm.cooling_setpoint_source),
            1
        );
        restored
            .core
            .hvac
            .record_control_error(hares_types::HaresError::Equipment(
                "stale preparation error".to_string(),
            ));
        restored.load_state(&blob).unwrap();
        assert_eq!(
            restored.core.preview_thermostat_mode, None,
            "a restore must drop the replaced run's transient preview"
        );
        assert!(!restored.core.hvac.has_control_error());
        assert_eq!(
            restored.update_control(&e),
            OperatingMode::Cooling,
            "the restored unit must resume ordinary direct-call control"
        );
        assert_eq!(
            shared_source_cursor(&restored.core.hvac.thermostat_fsm.cooling_setpoint_source),
            2,
            "restore must invalidate the replaced run's prepared schedule marker"
        );
    }

    #[test]
    fn checkpoint_restore_drops_unconsumed_transient_dispatch() {
        let cfg = ac_config();
        let mut e = env(30.0, 0.010, 18.0, 35.0);
        e.time_res = ChronoDuration::seconds(900);
        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &e).unwrap();
        let checkpoint = restored.save_state().unwrap();

        // A restore can replace a half-stepped unit after dispatch applied its
        // transient signal but before the step reached its reset tail.
        restored
            .apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        restored
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -500.0,
                degraded: false,
            })
            .unwrap();
        restored.load_state(&checkpoint).unwrap();

        let mut reference = AirConditioner::new(cfg.clone());
        reference.init(&cfg, &e).unwrap();
        reference.load_state(&checkpoint).unwrap();
        for eq in [&mut restored, &mut reference] {
            eq.prepare_control(&e);
            eq.update_control(&e);
            eq.step(&e, Duration::from_secs(900), &mut cooling_ports())
                .unwrap();
        }

        let reference_kw = reference.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(reference_kw > 0.0);
        assert_eq!(
            restored.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0),
            reference_kw,
            "restoring a checkpoint must not retain the replaced run's transient dispatch"
        );
        assert_eq!(
            restored.take_health_counts(),
            reference.take_health_counts(),
            "restoring a checkpoint must reset the solver-arrival flag too"
        );
    }

    #[test]
    fn runtime_fraction_tracks_post_control_duty_cycle() {
        let cfg = ac_config_with(|typed| typed.startup_cd = Some(0.0));
        let environment = env(30.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: None,
            component: None,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        assert!(
            (rtf - 0.5).abs() < 0.1,
            "Runtime fraction must reflect post-control duty cycle; got {rtf}"
        );
    }

    #[test]
    fn coarse_timestep_variable_speed_ideal_signal_selects_stage_from_capacity() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.20, 0.25, 0.30, 0.35]);
            typed.stage_shrs = Some(vec![0.75, 0.75, 0.75, 0.75]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        let mut environment = env(26.0, 0.010, 19.0, 35.0);
        environment.time_res = ChronoDuration::seconds(900);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -3_750.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();

        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(0.0);

        // 3750 W net sensible at SHR 0.75 needs 5000 W total, 62.5% of the
        // 8000 W top stage; on the stage net endpoints [1500, 3000, 4500, 6000]
        // it falls between stage 1 and stage 2, selecting stage 1.
        assert_eq!(eq.core.hvac.runtime.last_speed_index, 1);
        assert!(
            compressor_w > 0.0,
            "IdealCapacity=-3.75 kW net on a 4-speed ladder must energize the second stage, got compressor_w={compressor_w}"
        );
        assert!(
            (rtf - 1.0).abs() < 1e-9,
            "exact ideal-capacity stage selection must run continuously, got runtime_fraction={rtf}"
        );
        assert_eq!(
            eq.take_health_counts().curve_index_clamps,
            0,
            "the default shared curve pair must broadcast across the variable-speed bracket"
        );
    }

    #[test]
    fn cooling_core_output_matches_telemetry_and_ports() {
        let cfg = ac_config_with(|typed| typed.startup_cd = Some(0.0));
        let environment = env(30.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let operating_mode = eq.telemetry().get(tk::OPERATING_MODE).unwrap_or(-1.0);
        let core = eq.core_output();
        let core_electric_w = match core.flows.electric_w {
            Some(super::ElectricPower::Consumption(value)) => value,
            other => panic!("expected electric consumption flow, got {other:?}"),
        };

        assert!(
            (ports.electrical.net_active_w() - (electric_w)).abs() < 1e-3,
            "electrical port and telemetry must match: ports={} telemetry={electric_w}",
            ports.electrical.net_active_w()
        );
        assert!(
            (core_electric_w - electric_w).abs() < 1e-9,
            "CoreOutput electric flow and telemetry must match: core={core_electric_w} telemetry={electric_w}"
        );
        assert_eq!(core.state.operating_mode, Some(OperatingMode::Cooling));
        assert_eq!(operating_mode, 2.0);
        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "cooling thermal port must remove sensible heat, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// Reactive-power contract for the central AC: per-component Q
    /// (compressor pf 0.96, fan pf 0.87, crankcase resistive Q=0),
    /// REACTIVE declared, and port/CoreOutput/telemetry agree bit-for-bit.
    /// Off ⇒ Q == 0.
    #[test]
    fn cooling_reactive_power_pf_and_channels_agree() {
        let cfg = ac_config_with(|typed| typed.startup_cd = Some(0.0));
        let environment = env(30.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "central AC must declare REACTIVE"
        );
        assert_eq!(eq.core.zip.pf, 0.96, "class default compressor pf");
        assert_eq!(
            eq.core.fan_zip,
            crate::hvac::reactive::FAN_MOTOR_ZIP,
            "fan component uses the FAN motor ZIP"
        );
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let p_w = ports.electrical.load_power_w;
        assert!(p_w > 0.0, "cooling call must draw real power");
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).expect("compressor");
        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
        eprintln!(
            "DBG p_w={p_w} comp={compressor_w} fan={fan_w} sf={} mode={:?} use_ideal={} ideal_w={}",
            eq.core.hvac.config.space_fraction,
            eq.core.operating_mode,
            eq.core.use_ideal,
            eq.core.ideal_capacity_w
        );
        eprintln!(
            "DBG eir_by_stage={:?} caps={:?} duty={}",
            eq.core.hvac.config.eir_by_stage,
            eq.core.hvac.config.cooling_capacities_w,
            eq.core.hvac.runtime.duty_cycle
        );
        assert!(compressor_w > 0.0 && fan_w > 0.0);
        let q = ports.electrical.reactive_power_var;
        // Per-component: Q = P_comp·tan(acos(0.96)) + P_fan·tan(acos(0.87)).
        // No crankcase draw while cooling (warm OAT), space_fraction = 1.0.
        let expected = compressor_w * 0.96_f64.acos().tan() + fan_w * 0.87_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-9,
            "per-component Q must be comp·tan(acos(0.96)) + fan·tan(acos(0.87)): \
             q={q}, expected={expected}"
        );
        assert!(
            q < p_w * 0.87_f64.acos().tan(),
            "blend must lie below the all-fan bound"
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

        // Off case: zone in the deadband (21 °C, between heating 18+1 and
        // cooling 24−1) ⇒ no cooling call, no crankcase (warm OAT) ⇒ Q == 0.
        let off_env = env(21.0, 0.009, 18.0, 20.0);
        eq.update_control(&off_env);
        let mut off_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&off_env, Duration::from_secs(60), &mut off_ports)
            .unwrap();
        assert_eq!(off_ports.electrical.reactive_power_var, 0.0, "off ⇒ Q == 0");
        assert_eq!(
            eq.core_output().flows.reactive_power_var,
            Some(0.0),
            "off ⇒ CoreOutput Q == Some(0.0)"
        );
    }

    /// Rule R1 regression: the power factor affects only Q. Twin instances —
    /// one with the class pf 0.96, one with a constant-power sidecar override
    /// (pf 0 sentinel) — must produce bit-identical real power at every step
    /// and voltage.
    #[test]
    fn cooling_real_power_follows_the_row_and_reactive_follows_pf() {
        let config_pf = ac_config_with(|typed| {
            typed.startup_cd = Some(0.0);
            // The compressor-only unit: the fan would carry its own row's
            // multiplier (a different response), and this witness pins the
            // compressor's row.
            typed.fan_power_w = Some(0.0);
        });
        let mut config_nopf = config_pf.clone();
        config_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let mut eq_pf = AirConditioner::new(config_pf.clone());
        let mut eq_nopf = AirConditioner::new(config_nopf.clone());
        let mut environment = env(30.0, 0.010, 18.0, 35.0);
        eq_pf.init(&config_pf, &environment).unwrap();
        eq_nopf.init(&config_nopf, &environment).unwrap();

        let mut any_reactive = false;
        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            environment.grid.voltage_pu = *v;
            eq_pf.update_control(&environment);
            eq_nopf.update_control(&environment);
            let mut ports_pf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let mut ports_nopf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq_pf
                .step(&environment, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&environment, Duration::from_secs(60), &mut ports_nopf)
                .unwrap();
            // At the reference voltage the row's multiplier is exactly 1.0
            // and the twins' real powers agree bitwise; off nominal the
            // pf twin's real power follows its row's deep-sag form while
            // the constant-power twin stays flat (the recorded deep-sag
            // decision: the row governs the draw at the actual voltage).
            if *v == 1.0 {
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): at the reference voltage the twins' \
                     real powers must agree bitwise"
                );
            } else {
                let multiplier = hares_physics::zip::zip_defaults_for_class("Air Conditioner")
                    .expect("class row")
                    .deep_sag_real_multiplier(*v, true);
                let expected = ports_nopf.electrical.load_power_w * multiplier;
                assert!(
                    (ports_pf.electrical.load_power_w - expected).abs() < 1e-9,
                    "step {i} (v={v}): the row's twin must draw {expected} W \
                     (the row's deep-sag form), got \
                     {} W",
                    ports_pf.electrical.load_power_w
                );
            }
            assert_eq!(
                ports_nopf.electrical.reactive_power_var, 0.0,
                "pf-0 twin must produce zero reactive power"
            );
            if ports_pf.electrical.reactive_power_var != 0.0 {
                any_reactive = true;
            }
            environment.current_time += ChronoDuration::minutes(1);
        }
        assert!(
            any_reactive,
            "the pf 0.96 twin must produce reactive power while cooling"
        );
    }

    #[test]
    fn speed_index_appears_in_telemetry_when_cooling() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = None;
        });
        let environment = env(30.0, 0.010, 18.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let speed_index = eq.telemetry().get(tk::SPEED_INDEX);
        assert!(
            speed_index.is_some(),
            "SPEED_INDEX must be present in AC telemetry after a cooling step"
        );
        assert_eq!(
            speed_index.unwrap(),
            eq.core.hvac.runtime.last_speed_index as f64,
            "SPEED_INDEX telemetry must match hvac.last_speed_index"
        );
    }

    #[test]
    fn multi_speed_stage1_uses_second_biquadratic_pair() {
        // Directly verify that calculate_performance uses biquadratic pair N*2 for
        // cap and N*2+1 for EIR when last_speed_index=N.  Stage 0 curves have c0=1.0
        // (cap_ratio≈1.0); stage 1 cap curve has c0=2.0 (cap_ratio≈2.0).
        // When stage 1 is set, sensible_w must exceed the rated 4 kW capacity.
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![4_000.0, 4_000.0]);
            typed.stage_eirs = Some(vec![0.33, 0.33]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(26.0, 0.010, 19.0, 35.0);

        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &environment).unwrap();

        core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        core.operating_mode = OperatingMode::Cooling;
        core.hvac.runtime.duty_cycle = 1.0;
        core.hvac.runtime.last_speed_index = 1;

        let perf = core.calculate_performance(&environment, 15.0).unwrap();

        assert!(
            perf.sensible_cooling_w > 4_000.0,
            "stage-1 biquadratic (c0=2.0) must double cap_ratio; got sensible_w={}",
            perf.sensible_cooling_w
        );
    }

    #[test]
    fn multi_speed_max_stage_high_side_clamping() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![4_000.0, 4_000.0]);
            typed.stage_eirs = Some(vec![0.33, 0.33]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(26.0, 0.010, 19.0, 35.0);

        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &environment).unwrap();

        core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [0.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        core.operating_mode = OperatingMode::Cooling;
        core.hvac.runtime.duty_cycle = 1.0;
        core.hvac.config.speed_control_mode = SpeedControlMode::MultiSpeedInterpolated;
        core.hvac.runtime.last_speed_index = 1;
        core.hvac.runtime.last_speed_frac = 0.5;

        let perf = core.calculate_performance(&environment, 15.0).unwrap();

        assert!(
            perf.sensible_cooling_w > 0.0,
            "sensible cooling must be positive; got {}",
            perf.sensible_cooling_w
        );
        assert!(
            perf.compressor_w.is_finite() && perf.compressor_w >= 0.0,
            "compressor power must be finite and non-negative; got {}",
            perf.compressor_w
        );
        assert!(
            perf.shr > 0.0 && perf.shr <= 1.0,
            "SHR must be in (0, 1]; got {}",
            perf.shr
        );
    }

    #[test]
    fn multi_speed_max_stage_overprovisioned_curve_uses_last_valid_pair() {
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![4_000.0, 4_000.0]);
            typed.stage_eirs = Some(vec![0.33, 0.33]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(26.0, 0.010, 19.0, 35.0);

        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &environment).unwrap();

        core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        core.operating_mode = OperatingMode::Cooling;
        core.hvac.runtime.duty_cycle = 1.0;
        core.hvac.config.speed_control_mode = SpeedControlMode::MultiSpeedInterpolated;
        core.hvac.runtime.last_speed_index = 1;
        core.hvac.runtime.last_speed_frac = 0.5;

        let perf = core.calculate_performance(&environment, 15.0).unwrap();

        assert!(
            perf.sensible_cooling_w > 0.0,
            "sensible cooling must be positive; got {}",
            perf.sensible_cooling_w
        );
        assert!(
            perf.sensible_cooling_w < 10_000.0,
            "sensible cooling must not use over-provisioned pair (c0=100.0 would produce ~202kW); got {}",
            perf.sensible_cooling_w
        );
    }

    #[test]
    fn room_ac_explicit_shr_reaches_rated_shr() {
        let cfg = EquipmentConfig::from_typed(
            "RAC".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 3.412_141_633 / 10.0,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: None,
                shr: Some(0.65),
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        let environment = env(27.0, 0.010, 19.0, 35.0);
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        assert!(
            (eq.core.rated_shr - 0.65).abs() < 1e-12,
            "rated_shr must be 0.65 after init with shr=Some(0.65), got {}",
            eq.core.rated_shr
        );
    }

    #[test]
    fn checkpoint_thermostat_hysteresis_c() {
        let cfg = ac_config_with(|typed| {
            typed.hysteresis_c = Some(1.0);
        });
        let environment = env(28.0, 0.010, 19.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Apply a non-default deadband via ThermalSetpoint control.
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: Some(3.0),
        })
        .unwrap();
        assert_eq!(eq.core.hvac.thermostat_fsm.thermostat.hysteresis_c, 3.0);

        // Step once so state is fully populated.
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let state = eq.save_state().unwrap();

        // Create a fresh instance and restore.
        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        assert_eq!(
            restored.core.hvac.thermostat_fsm.thermostat.hysteresis_c, 1.0,
            "fresh instance must have config default"
        );

        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.core.hvac.thermostat_fsm.thermostat.hysteresis_c, 3.0,
            "thermostat_hysteresis_c must survive checkpoint round-trip"
        );
    }

    #[test]
    fn checkpoint_time_at_current_speed_s() {
        let cfg = ac_config_with(|typed| {
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(28.0, 0.010, 19.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Step 10 times at 60s to accumulate speed time.
        for _ in 0..10 {
            eq.update_control(&environment);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
        }

        let accumulated = eq.core.hvac.runtime.time_at_current_speed_s;
        assert!(
            accumulated > 0.0,
            "time_at_current_speed_s must be positive after stepping"
        );

        let state = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        assert_eq!(restored.core.hvac.runtime.time_at_current_speed_s, 0.0);

        restored.load_state(&state).unwrap();
        assert!(
            (restored.core.hvac.runtime.time_at_current_speed_s - accumulated).abs() < 1e-9,
            "time_at_current_speed_s must survive checkpoint; expected {accumulated}, got {}",
            restored.core.hvac.runtime.time_at_current_speed_s
        );
    }

    #[test]
    fn checkpoint_min_on_off_time_s() {
        let cfg = ac_config_with(|typed| {
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        let environment = env(28.0, 0.010, 19.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        eq.core.hvac.thermostat_fsm.min_on_time_s = 120.0;
        eq.core.hvac.thermostat_fsm.min_off_time_s = 180.0;

        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let state = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        assert_eq!(
            restored.core.hvac.thermostat_fsm.min_on_time_s, 0.0,
            "fresh instance must have default min_on_time_s=0"
        );
        assert_eq!(
            restored.core.hvac.thermostat_fsm.min_off_time_s, 0.0,
            "fresh instance must have default min_off_time_s=0"
        );

        restored.load_state(&state).unwrap();
        assert!(
            (restored.core.hvac.thermostat_fsm.min_on_time_s - 120.0).abs() < 1e-9,
            "min_on_time_s must survive checkpoint round-trip; expected 120.0, got {}",
            restored.core.hvac.thermostat_fsm.min_on_time_s
        );
        assert!(
            (restored.core.hvac.thermostat_fsm.min_off_time_s - 180.0).abs() < 1e-9,
            "min_off_time_s must survive checkpoint round-trip; expected 180.0, got {}",
            restored.core.hvac.thermostat_fsm.min_off_time_s
        );

        let t0 = environment.current_time;
        restored.core.hvac.thermostat_fsm.mode = ThermostatMode::Cooling;
        restored.core.hvac.thermostat_fsm.mode_start_at = Some(t0);

        let t60 = t0 + ChronoDuration::seconds(60);
        assert!(
            !restored
                .core
                .hvac
                .thermostat_fsm
                .can_transition_mode(ThermostatMode::Deadband, t60),
            "min_on_time_s=120 must block Cooling→Deadband at 60s after restore"
        );
        let t120 = t0 + ChronoDuration::seconds(120);
        assert!(
            restored
                .core
                .hvac
                .thermostat_fsm
                .can_transition_mode(ThermostatMode::Deadband, t120),
            "min_on_time_s=120 must release at 120s after restore"
        );
    }

    /// `startup_was_on`, `startup_c_d`, `startup_time_since_start_min`, and
    /// `reset_count` must survive a checkpoint round-trip. The edge-detection
    /// flag `was_on` gates whether the next on-step fires a fresh startup
    /// ramp; losing it at checkpoint would spuriously re-trigger the ramp on
    /// restore, and losing `reset_count` diverges the diagnostic counter.
    #[test]
    fn startup_config_survives_checkpoint_ac() {
        let cfg = ac_config_with(|typed| {
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.startup_cd = Some(0.25);
        });
        let environment = env(28.0, 0.010, 19.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.core.hvac.config.equipment_type = HvacEquipmentType::AshpHeatPumpCooling;
        eq.init(&cfg, &environment).unwrap();

        assert!(
            !eq.core.hvac.runtime.startup.was_on,
            "fresh was_on must be false"
        );
        assert_eq!(eq.core.hvac.runtime.startup.time_since_start_min, 0.0);
        assert!((eq.core.hvac.runtime.startup.c_d - 0.25).abs() < 1e-12);

        // Step with hot zone (28°C vs 24°C cooling setpoint): compressor
        // comes on, startup ramp begins.
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert!(
            eq.core.hvac.runtime.startup.was_on,
            "was_on must be true after compressor step"
        );
        let saved_timer = eq.core.hvac.runtime.startup.time_since_start_min;
        assert!(
            saved_timer > 0.0,
            "time_since_start_min must be positive after on-step"
        );

        let saved_c_d = eq.core.hvac.runtime.startup.c_d;
        eq.core.hvac.runtime.startup.reset_count = 4;

        let state = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        assert!(
            !restored.core.hvac.runtime.startup.was_on,
            "fresh was_on must be false"
        );
        assert_eq!(restored.core.hvac.runtime.startup.time_since_start_min, 0.0);

        restored.load_state(&state).unwrap();
        assert!(
            restored.core.hvac.runtime.startup.was_on,
            "was_on must survive checkpoint round-trip"
        );
        assert!(
            (restored.core.hvac.runtime.startup.c_d - saved_c_d).abs() < 1e-12,
            "c_d must survive checkpoint round-trip"
        );
        assert!(
            (restored.core.hvac.runtime.startup.time_since_start_min - saved_timer).abs() < 1e-12,
            "time_since_start_min must survive checkpoint round-trip"
        );
        assert_eq!(
            restored.core.hvac.runtime.startup.reset_count, 4,
            "reset_count must survive checkpoint round-trip"
        );
    }

    /// Regression for the step-level edge-detection wiring: `CoolingCore::step`
    /// must run the startup-ramp bookkeeping on every timestep, including
    /// off-steps. Drives a real `AirConditioner` through `step()` across
    /// on → off → on operating-mode transitions (not `capacity_multiplier`
    /// directly). Before the fix, the off-branch of `step()` never called
    /// `apply_startup_capacity_degradation`, so `was_on` stayed frozen at
    /// `true` for the whole off period and the restart step continued the old
    /// decayed ramp (timer 0.5 → 1.5 min) instead of firing a fresh one
    /// (timer reset → 0.5 min). OCHRE updates the equivalent previous-mode
    /// state unconditionally every timestep (HVAC.py:616).
    #[test]
    fn ac_step_off_step_clears_was_on_and_restart_fires_fresh_ramp() {
        let cfg = ac_config_with(|typed| {
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.startup_cd = Some(0.25);
        });
        // Hot zone (28 °C > 24 °C cooling setpoint) → compressor on.
        let hot = env(28.0, 0.010, 19.0, 35.0);
        // Cool zone (19 °C < 24 °C cooling setpoint) → compressor off.
        let cool = env(19.0, 0.010, 19.0, 35.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.core.hvac.config.equipment_type = HvacEquipmentType::AshpHeatPumpCooling;
        eq.init(&cfg, &hot).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // dt = 60 s → dt_min = 1.0, so a fresh ramp evaluates at t = 0.5 min.
        let dt = Duration::from_secs(60);

        // On-step: ramp starts.
        eq.update_control(&hot);
        eq.step(&hot, dt, &mut ports).unwrap();
        assert!(
            eq.core.hvac.runtime.startup.was_on,
            "was_on must be true after on-step"
        );
        assert!(
            (eq.core.hvac.runtime.startup.time_since_start_min - 0.5).abs() < 1e-12,
            "first on-step must set timer to 0.5·dt = 0.5 min, got {}",
            eq.core.hvac.runtime.startup.time_since_start_min
        );
        assert_eq!(
            eq.core.hvac.runtime.startup.reset_count, 1,
            "cold start must count one timer reset"
        );

        // Off-step: step() must record was_on = false while preserving the timer.
        eq.update_control(&cool);
        eq.step(&cool, dt, &mut ports).unwrap();
        assert!(
            !eq.core.hvac.runtime.startup.was_on,
            "off-step must record was_on = false so the next on-step is a \
             detectable off→on transition"
        );
        assert!(
            (eq.core.hvac.runtime.startup.time_since_start_min - 0.5).abs() < 1e-12,
            "off-step must preserve the timer, got {}",
            eq.core.hvac.runtime.startup.time_since_start_min
        );
        assert_eq!(
            eq.core.hvac.runtime.startup.reset_count, 1,
            "off-step must not count a timer reset"
        );

        // Restart step: true off→on transition → fresh ramp, not continued decay.
        eq.update_control(&hot);
        eq.step(&hot, dt, &mut ports).unwrap();
        let restart_timer = eq.core.hvac.runtime.startup.time_since_start_min;
        assert!(
            (restart_timer - 0.5).abs() < 1e-12,
            "restart must fire a fresh ramp (timer reset, then advanced to \
             0.5·dt = 0.5 min), not continue the old ramp to 1.5 min; got {restart_timer}"
        );
        assert!(
            eq.core.hvac.runtime.startup.was_on,
            "was_on must be true after restart step"
        );
        assert_eq!(
            eq.core.hvac.runtime.startup.reset_count, 2,
            "restart must count a second timer reset"
        );

        // The reported multiplier must be the fresh cold-start Winkler (2011)
        // value at t = 0.5 min (t_full = 20·0.25 + 0.4 = 5.4 min), not the
        // further-decayed continued-ramp value at t = 1.5 min.
        let t_full = 20.0 * 0.25_f64 + 0.4;
        let fresh = (-1.025_f64 * (-3.799_36_f64 * 0.5 / t_full).exp() + 1.025).clamp(0.0, 1.0);
        let reported = eq.telemetry().get(tk::STARTUP_MULTIPLIER).unwrap();
        assert!(
            (reported - fresh).abs() < 1e-9,
            "restart STARTUP_MULTIPLIER must equal fresh cold-start value \
             {fresh}, got {reported}"
        );
        let reported_timer = eq.telemetry().get(tk::TIME_SINCE_START_MIN).unwrap();
        assert!(
            (reported_timer - 0.5).abs() < 1e-12,
            "TIME_SINCE_START_MIN telemetry must report the fresh timer, got {reported_timer}"
        );
    }

    // ── Duct loss and main power telemetry ──────────────────────────────────

    /// AC duct_loss_w must equal served pre-DSE cooling * (1 - dse).
    /// ASHRAE 152. Uses served coil values, not post-DSE telemetry.
    #[test]
    fn ac_duct_loss_uses_pre_dse_served_capacity() {
        let cfg = ac_config_with(|c| {
            c.duct = DuctConfig {
                dse_cool: Some(0.8),
                ..DuctConfig::default()
            };
        });
        let mut eq = AirConditioner::new(cfg.clone());
        let e = env(28.0, 0.009, 19.0, 35.0);
        eq.init(&cfg, &e).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let duct_loss_w = eq.telemetry().get(tk::DUCT_LOSS_W).unwrap();
        let coil_sensible = eq.telemetry().get(tk::COIL_SENSIBLE_COOLING_W).unwrap();
        let coil_latent = eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap();
        let served = coil_sensible + coil_latent;
        let dse = eq.core.hvac.config.duct_dse.clamp(0.0, 1.0);
        let expected = served * (1.0 - dse);
        assert!(
            (duct_loss_w - expected).abs() < 1e-3,
            "duct_loss_w must be served * (1 - dse) = {expected}, got {duct_loss_w}"
        );
    }

    /// AC main_power_w equals compressor_w (total_input - fan = compressor).
    /// OCHRE HVAC.py:575.
    #[test]
    fn ac_main_power_equals_compressor_w() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = env(28.0, 0.009, 19.0, 35.0);
        eq.init(&cfg, &e).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let main_w = eq.telemetry().get(tk::MAIN_POWER_KW).unwrap();
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap();
        // Both telemetry values carry the served draw, so they are equal.
        assert!(
            (main_w - compressor_w).abs() < 1e-9,
            "AC main_power must equal compressor_w telemetry (both served draws), \
             got main={main_w} compressor={compressor_w}"
        );
    }

    /// Sub-metering telemetry (COMPRESSOR_KW, FAN_KW, CRANKCASE_KW) must be
    /// consistent with ELECTRIC_KW so components always sum to the unit
    /// total, and the declared fraction must not scale the sub-meters.
    #[test]
    fn ac_submeter_components_sum_to_total() {
        let sum_matches_total = |eq: &AirConditioner, label: &str| {
            let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap();
            let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap();
            let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap();
            let crankcase_w = eq.telemetry().get(tk::CRANKCASE_KW).unwrap();
            assert!(
                (compressor_w + fan_w + crankcase_w - electric_w).abs() < 1e-12,
                "{label}: sub-meter components must sum to the unit total: \
                 compressor={compressor_w} + fan={fan_w} + crankcase={crankcase_w} \
                 != electric={electric_w}"
            );
            electric_w
        };

        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = env(28.0, 0.009, 19.0, 35.0);
        eq.init(&cfg, &e).unwrap();
        eq.core.hvac.config.space_fraction = 0.6;

        // Phase 1: active cooling (warm OAT, no crankcase draw).
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
        let electric_w = sum_matches_total(&eq, "cooling");
        assert!(electric_w > 0.0, "cooling call must draw power");
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap();
        // The declared fraction no longer scales the telemetry sub-meter: it
        // reports the served compressor draw directly.
        assert!(
            (compressor_w - eq.core.last_compressor_w).abs() < 1e-12,
            "COMPRESSOR_KW telemetry must report the served compressor draw"
        );

        // Phase 2: compressor off at cold OAT — crankcase heater carries the
        // whole (scaled) draw and the sum invariant still holds.
        let off_env = env(21.0, 0.006, 18.0, 5.0);
        eq.update_control(&off_env);
        let mut off_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&off_env, Duration::from_secs(60), &mut off_ports)
            .unwrap();
        let electric_w = sum_matches_total(&eq, "crankcase standby");
        let crankcase_w = eq.telemetry().get(tk::CRANKCASE_KW).unwrap();
        assert!(
            crankcase_w > 0.0 && (electric_w - crankcase_w).abs() < 1e-12,
            "cold-OAT standby draw must be the crankcase heater alone \
             (crankcase={crankcase_w}, electric={electric_w})"
        );
    }

    /// latent_gains_w must equal the served pre-DSE coil latent (OCHRE
    /// HVAC.py:595 Latent Gains). It must NOT be the post-DSE latent_cooling_w
    /// (80% of the served value at dse=0.8) and must NOT scale the served coil
    /// latent by the declared fraction.
    #[test]
    fn ac_latent_gains_is_the_served_coil_latent_without_a_second_scaling() {
        let cfg = ac_config_with(|c| {
            c.fraction_load_served = Some(0.5);
            c.duct = DuctConfig {
                dse_cool: Some(0.8),
                ..DuctConfig::default()
            };
        });
        let mut eq = AirConditioner::new(cfg.clone());
        let e = env(28.0, 0.009, 19.0, 35.0);
        eq.init(&cfg, &e).unwrap();

        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let latent_gains_w = eq.telemetry().get(tk::LATENT_GAINS_W).unwrap();
        let coil_latent = eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap();
        let sf = eq.core.hvac.config.space_fraction;
        assert!(coil_latent > 0.0, "the fixture must serve latent cooling");
        assert!(
            (latent_gains_w - coil_latent).abs() < 1e-9,
            "latent_gains_w must equal the served coil latent {coil_latent}, got {latent_gains_w}"
        );
        assert!(
            (latent_gains_w - coil_latent * sf).abs() > 1e-9,
            "latent_gains_w must not scale the served coil latent by the fraction a second time"
        );
        // Verify it is NOT the post-DSE value.
        let post_dse_latent = eq.telemetry().get(tk::LATENT_COOLING_W).unwrap();
        assert!(
            (latent_gains_w - post_dse_latent).abs() > 1e-3,
            "latent_gains_w must NOT equal post-DSE latent_cooling_w; got gains={latent_gains_w} post_dse={post_dse_latent}"
        );
    }

    // -----------------------------------------------------------------------
    // Charge defect ratio — DoD physics-level regression tests
    //
    // These verify that the correction is actually applied to the rated
    // capacity and EIR values in hares-equipment (not just propagated
    // through the typed config). A change to the coefficient constants
    // or to the ordering of the correction relative to other init steps
    // will cause these tests to fail.
    // -----------------------------------------------------------------------

    fn ac_charge_defect_config(charge_defect_ratio: Option<f64>) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                charge_defect_ratio,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 8_000.0,
                eir: 0.25,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
                fraction_load_served: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn charge_defect_reduces_rated_cooling_capacity_and_raises_eir() {
        // r = -0.10 (10% undercharge):
        //   capacity × (1 + 0.9 × (−0.10)) = × 0.91 — cooling output falls 9 %
        //   EIR     × (1 + (−0.9) × (−0.10)) = × 1.09 — efficiency degrades 9 %
        // This matches the physics: an undercharged compressor moves less
        // refrigerant and works harder per unit of cooling, so COP falls.
        // Reference: OpenStudio-HPXML (NREL) hvac.rb installation-quality EMS
        // model confirms EIR rises for undercharge (p_values give Y_CH_COP < 1
        // relative to Y_CH_Q for negative f_ch).
        let cfg = ac_charge_defect_config(Some(-0.10));
        let mut ac = AirConditioner::new(cfg.clone());
        let e = env(26.0, 0.010, 19.0, 35.0);
        ac.init(&cfg, &e).unwrap();

        let capacity = ac.core.hvac.config.cooling_capacities_w[0];
        let expected_cap = 8_000.0 * 0.91;
        assert!(
            (capacity - expected_cap).abs() / expected_cap < 1e-3,
            "charge_defect_ratio=-0.10 must reduce capacity by 9%; expected {expected_cap} got {capacity}"
        );

        let eir = ac.core.hvac.config.eir_by_stage[0];
        let expected_eir = 0.25 * 1.09;
        assert!(
            (eir - expected_eir).abs() / expected_eir < 1e-3,
            "charge_defect_ratio=-0.10 must raise EIR by 9% (efficiency degrades); expected {expected_eir} got {eir}"
        );
    }

    #[test]
    fn zero_charge_defect_leaves_capacity_and_eir_unchanged() {
        let cfg = ac_charge_defect_config(Some(0.0));
        let mut ac = AirConditioner::new(cfg.clone());
        let e = env(26.0, 0.010, 19.0, 35.0);
        ac.init(&cfg, &e).unwrap();

        let capacity = ac.core.hvac.config.cooling_capacities_w[0];
        assert!(
            (capacity - 8_000.0).abs() < 1e-9,
            "charge_defect_ratio=0.0 must leave capacity unchanged; got {capacity}"
        );

        let eir = ac.core.hvac.config.eir_by_stage[0];
        assert!(
            (eir - 0.25).abs() < 1e-9,
            "charge_defect_ratio=0.0 must leave EIR unchanged; got {eir}"
        );
    }

    #[test]
    fn absent_charge_defect_leaves_capacity_and_eir_unchanged() {
        let cfg = ac_charge_defect_config(None);
        let mut ac = AirConditioner::new(cfg.clone());
        let e = env(26.0, 0.010, 19.0, 35.0);
        ac.init(&cfg, &e).unwrap();

        let capacity = ac.core.hvac.config.cooling_capacities_w[0];
        assert!(
            (capacity - 8_000.0).abs() < 1e-9,
            "absent charge_defect_ratio must leave capacity unchanged; got {capacity}"
        );

        let eir = ac.core.hvac.config.eir_by_stage[0];
        assert!(
            (eir - 0.25).abs() < 1e-9,
            "absent charge_defect_ratio must leave EIR unchanged; got {eir}"
        );
    }

    // Regression: RoomAcConfig { crankcase_heater_w: None } must default to 0 kW,
    // not the central-AC default of 0.05 kW. Room ACs have no crankcase heater
    // per OCHRE convention (OCHRE HVAC.py: room/window ACs use 0 W crankcase).
    // OAT at 5 °C — below central-AC threshold (12.8 °C) — distinguishes the two:
    //   Room AC correct:    crankcase = 0.0 kW (no heater)
    //   Central AC default: crankcase = 0.05 kW (wrong for Room AC)
    #[test]
    fn room_ac_crankcase_none_defaults_to_zero_not_central_ac_default() {
        let cfg = EquipmentConfig::from_typed(
            "RAC".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 0.33,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_source: None,
                    heating_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W),
                shr: None,
                startup_cd: None,
                // Intentionally None: the equipment init must default to 0.0 kW (Room AC),
                // not 0.05 kW (central-AC default used if the code path is wrong).
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();

        let mut rac = RoomAC::new(cfg.clone());
        // Zone in deadband (21 °C, between heating=18 °C and cooling=24 °C).
        // OAT = 5 °C — below central-AC crankcase threshold (12.8 °C).
        // Compressor is off; crankcase heater power must be 0 kW for Room AC.
        let e = env(21.0, 0.010, 15.0, 5.0);
        rac.init(&cfg, &e).unwrap();
        rac.update_control(&e);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        rac.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "Room AC crankcase_heater_w=None must default to 0 kW (no crankcase heater); \
             central-AC default would draw 0.05 kW at 5 °C. Got {}",
            ports.electrical.net_active_w()
        );
    }

    #[test]
    fn thermal_setpoint_delta_adjusts_cooling_setpoint_on_ac() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let env_state = env(28.0, 0.010, 19.0, 35.0);
        eq.init(&cfg, &env_state).unwrap();

        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::THERMAL_SETPOINT_DELTA),
            "AirConditioner must declare THERMAL_SETPOINT_DELTA capability"
        );

        let baseline = eq.core.hvac.effective_setpoints();

        // Dispatch ThermalSetpointDelta: raise cooling setpoint by 1 °C.
        eq.apply_control(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: None,
            cooling_delta_c: Some(1.0),
        })
        .unwrap();

        let adjusted = eq.core.hvac.effective_setpoints();
        let expected_cooling = baseline.cooling_c + 1.0;
        assert!(
            (adjusted.cooling_c - expected_cooling).abs() < 1e-9,
            "cooling setpoint must increase by 1 °C: baseline={}, expected={}, got={}",
            baseline.cooling_c,
            expected_cooling,
            adjusted.cooling_c,
        );
        // Heating setpoint unchanged — delta only specified for cooling.
        assert_eq!(
            adjusted.heating_c, baseline.heating_c,
            "heating setpoint must not change when only cooling_delta_c is specified"
        );
    }

    /// Every signal variant corresponding to a declared capability must
    /// return Ok(()) when dispatched to the AirConditioner (regression
    /// guard) AND land on an explicit control arm: each dispatched variant
    /// must change the state field it drives. This pins the former gated
    /// catch-all check over the `ControlSignal` variants: a new variant
    /// with a declared capability that silently no-ops in the catch-all
    /// fails here.
    #[test]
    fn all_declared_ac_capabilities_return_ok_on_apply_control() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let env_state = env(28.0, 0.010, 19.0, 35.0);
        eq.init(&cfg, &env_state).unwrap();

        let declared = eq.descriptor().control_capabilities;

        let signals: &[(&str, ControlSignal)] = &[
            (
                "ThermalSetpoint",
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_c: Some(24.0),
                    deadband_c: Some(1.5),
                },
            ),
            (
                "ThermalSetpointDelta",
                ControlSignal::ThermalSetpointDelta {
                    heating_delta_c: None,
                    cooling_delta_c: Some(1.0),
                },
            ),
            (
                "DutyCycle",
                ControlSignal::DutyCycle {
                    on_fraction: 0.5,
                    period_s: None,
                    component: None,
                },
            ),
            (
                "LoadFraction",
                ControlSignal::LoadFraction { fraction: 0.8 },
            ),
            (
                "PowerLimit",
                ControlSignal::PowerLimit {
                    max_power_w: 2000.0,
                    ramp_rate_w_per_s: None,
                },
            ),
            (
                "ModeOverride",
                ControlSignal::ModeOverride {
                    mode: OperatingMode::Cooling,
                },
            ),
            (
                "DemandResponse",
                ControlSignal::DemandResponse {
                    level: DRLevel::Moderate,
                    duration_s: None,
                },
            ),
            (
                "IdealCapacity",
                ControlSignal::IdealCapacity {
                    capacity_w: -3_000.0,
                    degraded: false,
                },
            ),
            (
                "MaxCapacityFraction",
                ControlSignal::MaxCapacityFraction { fraction: 0.75 },
            ),
        ];

        // Control state before the dispatch loop, for the effect assertions.
        let baseline_hysteresis = eq.core.hvac.thermostat_fsm.thermostat.hysteresis_c;
        let baseline_duty = eq.core.ctrl_duty_cycle;
        let baseline_load = eq.core.ctrl_load_fraction;
        let baseline_limit = eq.core.ctrl_power_limit_w;
        let baseline_mode = eq.core.ctrl_mode_override;
        let baseline_dr = eq.core.dr_level;
        let baseline_ideal = eq.core.ideal_capacity_w;
        let baseline_max_cap = eq.core.hvac.control.max_capacity_fraction;

        for (label, signal) in signals {
            let required = signal.required_capability();
            assert!(
                declared.contains(required),
                "test invariant: signal '{label}' requires capability {required:?} \
                 which must be in AC's declared capabilities {declared:?}",
            );
            let result = eq.apply_control(signal);
            assert!(
                result.is_ok(),
                "apply_control for '{label}' signal must return Ok(()), got {result:?}",
            );
            // Each declared variant must land on an explicit arm and move the
            // state field it drives; only ThermalSetpointDelta is routed
            // through the hvac catch-all path (its effects are setpoint-side
            // and pinned by the ThermalSetpointDelta test above).
            let changed = match signal {
                ControlSignal::ThermalSetpoint { .. } => {
                    eq.core.hvac.thermostat_fsm.thermostat.hysteresis_c != baseline_hysteresis
                }
                ControlSignal::ThermalSetpointDelta { .. } => true,
                ControlSignal::DutyCycle { .. } => eq.core.ctrl_duty_cycle != baseline_duty,
                ControlSignal::LoadFraction { .. } => eq.core.ctrl_load_fraction != baseline_load,
                ControlSignal::PowerLimit { .. } => eq.core.ctrl_power_limit_w != baseline_limit,
                ControlSignal::ModeOverride { .. } => eq.core.ctrl_mode_override != baseline_mode,
                ControlSignal::DemandResponse { .. } => eq.core.dr_level != baseline_dr,
                ControlSignal::IdealCapacity { .. } => eq.core.ideal_capacity_w != baseline_ideal,
                ControlSignal::MaxCapacityFraction { .. } => {
                    eq.core.hvac.control.max_capacity_fraction != baseline_max_cap
                }
                other => panic!("unhandled ControlSignal variant in test: {other:?}"),
            };
            assert!(
                changed,
                "signal '{label}' must reach an explicit control arm and change \
                 the state it drives, not fall through to the catch-all"
            );
        }
    }

    // ── Minimum OAT compressor lockout tests ────────────────────────────

    fn oat_lockout_env(outdoor_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 28.0,
                humidity_ratio: 0.010,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// Create and init an AirConditioner with a specific `min_oat_cooling_c` and speed mode.
    fn init_ac_with_lockout(min_oat_cooling_c: f64, n_speeds: u8) -> AirConditioner {
        let inner_cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 0.25,
            shr: None,
            number_of_speeds: n_speeds,
            stage_capacities_w: if n_speeds >= 4 {
                Some(vec![3_000.0, 6_000.0, 8_000.0, 10_000.0])
            } else {
                None
            },
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                cooling_setpoint_c: Some(24.0),
                heating_setpoint_c: Some(18.0),
                heating_setpoint_source: None,
                cooling_setpoint_source: None,
                ..HvacSetpointConfig::default()
            },
            hysteresis_c: Some(1.0),
            airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: Some(min_oat_cooling_c),
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        let cfg =
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), inner_cfg)
                .unwrap();
        let mut ac = AirConditioner::new(cfg.clone());
        let init_env = oat_lockout_env(30.0);
        ac.init(&cfg, &init_env).expect("init must succeed");
        ac
    }

    /// Single-speed AC: update_control forces Off when OAT is below the
    /// compressor lockout threshold, even though the thermostat calls for cooling.
    #[test]
    fn cooling_locked_out_below_min_oat_single_speed() {
        let mut ac = init_ac_with_lockout(-25.0, 1);
        let env_cold = oat_lockout_env(-30.0);
        let mode = ac.update_control(&env_cold);
        assert_eq!(mode, OperatingMode::Off, "lockout must suppress cooling");
    }

    /// Variable-speed AC: update_control forces Off below the lockout threshold.
    #[test]
    fn cooling_locked_out_below_min_oat_variable_speed() {
        let mut ac = init_ac_with_lockout(-25.0, 4);
        let env_cold = oat_lockout_env(-30.0);
        let mode = ac.update_control(&env_cold);
        assert_eq!(mode, OperatingMode::Off);
    }

    /// Cooling operates normally when OAT is at or above the lockout threshold.
    #[test]
    fn cooling_operates_when_oat_above_min() {
        let mut ac = init_ac_with_lockout(-25.0, 1);
        let env_warm = oat_lockout_env(30.0);
        let mode = ac.update_control(&env_warm);
        assert_eq!(mode, OperatingMode::Cooling);
    }

    /// At exactly the lockout threshold, cooling is not suppressed.
    #[test]
    fn cooling_operates_at_lockout_threshold() {
        let mut ac = init_ac_with_lockout(-20.0, 1);
        let env_at_threshold = oat_lockout_env(-20.0);
        let mode = ac.update_control(&env_at_threshold);
        assert_eq!(mode, OperatingMode::Cooling);
    }

    /// The lockout condition is evaluated each step. After a lockout step, a
    /// subsequent warm step recovers to normal operation.
    #[test]
    fn lockout_flag_reset_on_warm_step() {
        let mut ac = init_ac_with_lockout(-25.0, 1);

        // Step 1: cold — lockout active, returns Off.
        let mode = ac.update_control(&oat_lockout_env(-30.0));
        assert_eq!(mode, OperatingMode::Off);

        // Step 2: warm — cooling operates.
        let mode = ac.update_control(&oat_lockout_env(30.0));
        assert_eq!(mode, OperatingMode::Cooling);
    }

    /// Cooling telemetry flag is published in step() when lockout was active.
    #[test]
    fn cooling_oat_lockout_telemetry_published() {
        let mut ac = init_ac_with_lockout(-25.0, 1);
        let env_cold = oat_lockout_env(-30.0);

        ac.update_control(&env_cold);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let dt = Duration::from_secs(60);
        ac.step(&env_cold, dt, &mut ports).expect("step");

        let val = ac.telemetry().get(tk::COOLING_OAT_LOCKOUT);
        assert!(
            (val.unwrap_or(0.0) - 1.0).abs() < 1e-9,
            "COOLING_OAT_LOCKOUT must be 1.0 when lockout active, got {val:?}"
        );
    }

    /// Cooling telemetry flag is 0.0 when lockout is not active.
    #[test]
    fn cooling_oat_lockout_telemetry_zero_when_normal() {
        let mut ac = init_ac_with_lockout(-25.0, 1);
        let env_warm = oat_lockout_env(30.0);

        ac.update_control(&env_warm);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let dt = Duration::from_secs(60);
        ac.step(&env_warm, dt, &mut ports).expect("step");

        let val = ac.telemetry().get(tk::COOLING_OAT_LOCKOUT);
        assert!(
            (val.unwrap_or(1.0) - 0.0).abs() < 1e-9,
            "COOLING_OAT_LOCKOUT must be 0.0 when not locked out"
        );
    }

    #[test]
    fn ac_cop_clamped_to_physical_range() {
        // AC with pathological capacity curve (c0=100 × rated) and identity
        // eir curve produces unbounded COP ~1033. Verify telemetry COP is
        // clamped to [0.0, 8.0].
        let mut cfg = ac_config();
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[100,0,0,0,0,0]".into(),
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), "[1,0,0,0,0,0]".into());
        // Zone at 26°C (above 24°C setpoint) so AC runs, OAT 30°C.
        let e = env(26.0, 0.009, 18.0, 30.0);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let cop = eq.telemetry().get(tk::COP).unwrap_or(-1.0);
        assert!(
            cop.is_finite() && (0.0..=8.0).contains(&cop),
            "AC cooling COP must be in [0.0, 8.0], got {cop}"
        );
        // Unclamped COP would be ~1033; clamping must have reduced it.
        assert!(
            cop < 100.0,
            "COP must have been clamped below 100 (raw ~1033), got {cop}"
        );
    }

    /// Two-stage central AC with per-stage SHR [0.80, 0.70]: coil Ao values
    /// must differ between stages, confirming each stage uses its own SHR
    /// rather than the first stage's rated SHR for all stages.
    #[test]
    fn multi_stage_shr_produces_different_ao_by_stage() {
        let cfg = ac_config_with(|typed| {
            typed.stage_capacities_w = Some(vec![8_000.0, 12_000.0]);
            typed.stage_eirs = Some(vec![0.33, 0.30]);
            typed.stage_shrs = Some(vec![0.80, 0.70]);
            typed.number_of_speeds = 2;
            typed.startup_cd = Some(0.0);
        });

        let mut eq = AirConditioner::new(cfg.clone());
        let environment = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &environment).unwrap();

        assert_eq!(
            eq.core.coil_ao_by_stage.len(),
            2,
            "two-stage AC must have two Ao entries"
        );
        assert!(
            (eq.core.coil_ao_by_stage[0] - eq.core.coil_ao_by_stage[1]).abs() > 1e-6,
            "Ao values differ between stages when per-stage SHR differs"
        );
        assert_eq!(
            eq.core.stage_shrs,
            vec![0.80, 0.70],
            "per-stage SHR values preserved after init"
        );
        // AHRI 210/240 rated conditions correspond to full-load (last) stage.
        assert!(
            (eq.core.rated_shr - 0.70).abs() < 1e-9,
            "rated_shr should equal full-load stage SHR (last element of stage_shrs)"
        );
    }

    /// When per-stage SHRs are provided on a multi-speed AC, `rated_shr`
    /// must be the full-load (last) stage value, not the lowest speed's.
    /// The validation permits 1, 2, or 4 speeds, so the test uses 4 stages
    /// while checking that the last stage supplies the rated value.
    #[test]
    fn rated_shr_is_full_load_stage_shr() {
        let cfg = ac_config_with(|typed| {
            typed.stage_capacities_w = Some(vec![5_000.0, 6_500.0, 8_000.0, 10_000.0]);
            typed.stage_eirs = Some(vec![0.35, 0.33, 0.32, 0.30]);
            typed.stage_shrs = Some(vec![0.82, 0.76, 0.74, 0.72]);
            typed.number_of_speeds = 4;
            typed.startup_cd = Some(0.0);
        });

        let mut eq = AirConditioner::new(cfg.clone());
        let environment = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &environment).unwrap();

        assert!(
            (eq.core.rated_shr - 0.72).abs() < 1e-9,
            "rated_shr ({}) must equal full-load stage SHR (0.72), not lowest stage (0.82)",
            eq.core.rated_shr
        );
    }

    /// Regression: with per-stage SHRs [0.85, 0.70], `rated_shr` must be 0.70
    /// so that the `rated_latent_w = rated_cap_w * (1.0 - rated_shr)` observe
    /// diagnostic uses the correct full-load SHR rather than the incorrect
    /// first-stage SHR.
    #[test]
    fn rated_latent_baseline_uses_full_load_shr() {
        let cfg = ac_config_with(|typed| {
            typed.stage_capacities_w = Some(vec![6_000.0, 10_000.0]);
            typed.stage_eirs = Some(vec![0.35, 0.30]);
            typed.stage_shrs = Some(vec![0.85, 0.70]);
            typed.number_of_speeds = 2;
            typed.startup_cd = Some(0.0);
        });

        let mut eq = AirConditioner::new(cfg.clone());
        let environment = env(28.0, 0.012, 20.0, 35.0);
        eq.init(&cfg, &environment).unwrap();

        assert!(
            (eq.core.rated_shr - 0.70).abs() < 1e-9,
            "rated_shr ({}) must be full-load stage SHR (0.70), not lowest stage (0.85)",
            eq.core.rated_shr
        );

        let rated_cap_w = eq
            .core
            .hvac
            .config
            .cooling_capacities_w
            .last()
            .copied()
            .unwrap();
        // rated_latent_w = rated_cap_w * (1.0 - rated_shr)
        // Correct:  10_000 * (1.0 - 0.70) = 3_000 W
        // Old bug:  10_000 * (1.0 - 0.85) = 1_500 W (understates latent baseline)
        let actual_rated_latent_w = rated_cap_w * (1.0 - eq.core.rated_shr);
        let buggy_rated_latent_w = rated_cap_w * (1.0 - 0.85);
        assert!(
            (actual_rated_latent_w - 3_000.0).abs() < 1e-9,
            "rated_latent_w ({}) should be 3_000 W with full-load SHR=0.70",
            actual_rated_latent_w
        );
        assert!(
            (buggy_rated_latent_w - 1_500.0).abs() < 1e-9,
            "old bug would compute rated_latent_w=1_500 W using wrong first-stage SHR=0.85"
        );
        assert!(
            actual_rated_latent_w > buggy_rated_latent_w,
            "fix produces larger rated_latent_w baseline (3_000 > 1_500)"
        );
        #[cfg(feature = "observe")]
        assert!(
            (eq.telemetry().get("rated_latent_w").unwrap() - 3_000.0).abs() < 1e-9,
            "the published diagnostic must carry the same top-stage latent capacity"
        );
    }

    #[test]
    fn take_health_counts_reports_and_resets_curve_index_clamps() {
        let mut eq = AirConditioner::new(ac_config());
        eq.core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let _ = eq.core.hvac.evaluate_biquadratic(4, 20.0, 30.0);
        let counts = Equipment::take_health_counts(&mut eq);
        assert_eq!(
            counts.curve_index_clamps, 1,
            "one out-of-bounds evaluation → one clamp"
        );
        assert_eq!(
            Equipment::take_health_counts(&mut eq).curve_index_clamps,
            0,
            "take resets the counters"
        );
    }

    #[test]
    fn room_ac_take_health_counts_reports_and_resets_curve_index_clamps() {
        let mut eq = RoomAC::new(room_ac_config());
        eq.core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let _ = eq.core.hvac.evaluate_biquadratic(5, 20.0, 30.0);
        let counts = Equipment::take_health_counts(&mut eq);
        assert_eq!(counts.curve_index_clamps, 1);
        assert_eq!(
            Equipment::take_health_counts(&mut eq).curve_index_clamps,
            0,
            "take resets the counters"
        );
    }

    // --- The outdoor-air economizer's witnesses ---
    //
    // The damper's two positions and the changeover's edges: the cooling
    // call with the outdoor dry-bulb below the changeover setpoint opens
    // the damper to the free-cooling position and defers the DX stage load
    // by the outdoor air's sensible cooling; a warm outdoor, a lockout hold
    // or no cooling call rests the damper at the minimum position (the IAQ
    // floor) with the mechanical cooling running.

    use crate::hvac::oa_damper::{EconomizerConfig, OaDamperConfig};

    /// The economizer's fixture damper: the minimum position passes
    /// 0.05 m3/s (the IAQ floor), the design flow is 0.5 m3/s, the humid
    /// lockout's dew point is 13 C and the cold lockout's floor is -5 C.
    fn economizer_config() -> EconomizerConfig {
        EconomizerConfig {
            changeover_setpoint_c: 10.0,
            damper: OaDamperConfig {
                minimum_oa_flow_m3_s: 0.05,
                design_oa_flow_m3_s: 0.5,
                max_oa_dew_point_c: Some(13.0),
                min_oa_temp_c: Some(-5.0),
            },
        }
    }

    /// The AC's config with the economizer, the crankcase heater silenced
    /// (its standby draw is not the economizer's story).
    fn economizer_ac_config(mutator: impl FnOnce(&mut EconomizerConfig)) -> EquipmentConfig {
        ac_config_with(|typed| {
            typed.crankcase_heater_w = Some(0.0);
            let mut econ = economizer_config();
            mutator(&mut econ);
            typed.economizer = Some(econ);
        })
    }

    /// The test env with a controllable outdoor humidity ratio (the humid
    /// lockout's edge reads the outdoor dew point).
    fn env_with_oa(zone_temp_c: f64, outdoor_c: f64, outdoor_w: f64) -> EnvironmentState {
        let mut e = env(zone_temp_c, 0.01, 19.0, outdoor_c);
        e.weather.outdoor_humidity_ratio = outdoor_w;
        e
    }

    fn cooling_ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        }
    }

    #[test]
    fn economizer_damper_opens_below_changeover_and_rests_minimum_above() {
        let cfg = economizer_ac_config(|_| {});
        let mut eq = AirConditioner::new(cfg.clone());
        // The zone above setpoint (26 vs 24): the cooling call; the outdoor
        // one degree either side of the 10 C changeover (ASHRAE 90.1-2022
        // 6.5.1.4 guidance). The damper's positions are its two values:
        // full open below the changeover, the minimum's fraction above.
        let cool = env_with_oa(26.0, 9.0, 0.005);
        eq.init(&cfg, &cool).unwrap();
        assert_eq!(eq.update_control(&cool), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&cool, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            eq.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            Some(1.0),
            "below the changeover the free-cooling position is the full open"
        );
        assert_eq!(
            eq.telemetry().get(tk::ECONOMIZER_OA_FLOW_M3_S),
            Some(0.5),
            "the free-cooling position passes the design flow"
        );
        assert_eq!(
            eq.telemetry().get(tk::COMPRESSOR_KW),
            Some(0.0),
            "the design flow's outdoor air at a 17 K difference carries more than \
             the stage load: the compressor defers to zero"
        );
        let supply_temp_c = eq.telemetry().get(tk::SUPPLY_TEMP_C).unwrap();
        assert!(
            supply_temp_c > 26.0,
            "the fixture's fan shaft heat must raise the coil entering air above the \
             26 C zone, got {supply_temp_c} C"
        );
        assert_eq!(
            eq.telemetry().get(tk::APPARATUS_DEW_POINT_C),
            Some(supply_temp_c),
            "with the DX coil fully deferred, ADP rests at the fan-heated entering air"
        );
        assert_eq!(
            eq.telemetry().get(tk::BYPASS_FACTOR),
            Some(1.0),
            "with the DX coil fully deferred, all air bypasses the coil"
        );
        assert!(
            eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0) > 0.0,
            "the fan keeps running while the compressor defers"
        );
        assert_eq!(
            eq.telemetry().get(tk::OPERATING_MODE),
            Some(OperatingMode::Cooling.as_code()),
            "the fan's delivery keeps the unit's active cooling mode"
        );

        let warm = env_with_oa(26.0, 11.0, 0.005);
        let mut eq_warm = AirConditioner::new(cfg.clone());
        eq_warm.init(&cfg, &warm).unwrap();
        assert_eq!(eq_warm.update_control(&warm), OperatingMode::Cooling);
        let mut ports_warm = cooling_ports();
        eq_warm
            .step(&warm, Duration::from_secs(60), &mut ports_warm)
            .unwrap();
        assert_eq!(
            eq_warm.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            Some(0.1),
            "above the changeover the damper rests at the minimum position: \
             the IAQ floor's 0.05 m3/s over the 0.5 m3/s design flow"
        );
        assert!(
            eq_warm
                .telemetry()
                .get(tk::ECONOMIZER_OA_FLOW_M3_S)
                .is_some_and(|f| (f - 0.05).abs() < 1e-9),
            "the minimum position passes the IAQ floor's flow at the fan's duty"
        );
        let credit_warm = eq_warm
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(f64::NAN);
        let credit_cool = eq
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(f64::NAN);
        // The position's assert above carries the changeover's edge; the
        // credit's monotone check confirms the smaller flow's smaller
        // credit at this step's own temperature difference and fan duty.
        assert!(
            credit_warm < credit_cool,
            "above the changeover the damper's credit must be smaller than \
             the free-cooling position's: {credit_warm} vs {credit_cool}"
        );
        assert!(
            eq_warm.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0) > 0.0,
            "the mechanical cooling runs above the changeover: the minimum \
             position's credit is a tenth of the load, not the whole of it"
        );
    }

    #[test]
    fn partial_bus_availability_scales_economizer_delivery() {
        let cfg = economizer_ac_config(|_| {});
        let run = |state: &EnvironmentState| {
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            eq.update_control(state);
            let mut ports = cooling_ports();
            eq.step(state, Duration::from_secs(60), &mut ports).unwrap();
            eq
        };

        let full = run(&env_with_oa(26.0, 9.0, 0.005));
        let mut transfer_env = env_with_oa(26.0, 9.0, 0.005);
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        for key in [tk::ECONOMIZER_OA_FLOW_M3_S, tk::ECONOMIZER_FREE_COOLING_W] {
            let full_value = full.telemetry().get(key).unwrap();
            let partial_value = partial.telemetry().get(key).unwrap();
            assert!(full_value > 0.0, "fixture: {key} must be active");
            assert!(
                (partial_value - full_value * 0.5).abs() < 1e-9 * full_value,
                "{key} must follow the energized fraction: full {full_value}, partial {partial_value}"
            );
        }
    }

    #[test]
    fn economizer_humid_lockout_holds_damper_minimum_and_runs_mechanical_cooling() {
        let cfg = economizer_ac_config(|_| {});
        let mut eq = AirConditioner::new(cfg.clone());
        // Outdoor air one degree below the changeover but humid: the dew
        // point above the 13 C limit. The damper cannot dehumidify; the
        // lockout holds it at the minimum with the mechanical cooling
        // running (EnergyPlus MixedAir.cc Checksetpoints: the DPTempLim
        // gate drops OutAirSignal to OutAirMinFrac with the economizer
        // off).
        let humid = env_with_oa(26.0, 9.0, 0.012);
        let dew = hares_physics::psychrometrics::dew_point(0.012, 101_325.0);
        assert!(
            dew > 13.0,
            "the fixture's outdoor state must sit above the lockout's dew point: {dew}"
        );
        // The damper-free... the free-cooling reference at the same dry bulb:
        // the credit the lockout's minimum position must sit under.
        let mut eq_free = AirConditioner::new(cfg.clone());
        let dry_ref = env_with_oa(26.0, 9.0, 0.005);
        eq_free.init(&cfg, &dry_ref).unwrap();
        assert_eq!(eq_free.update_control(&dry_ref), OperatingMode::Cooling);
        let mut ports_free = cooling_ports();
        eq_free
            .step(&dry_ref, Duration::from_secs(60), &mut ports_free)
            .unwrap();
        let credit_free = eq_free
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(f64::NAN);
        assert!(
            credit_free > 0.0,
            "the free-cooling reference must carry the design flow's credit"
        );

        eq.init(&cfg, &humid).unwrap();
        assert_eq!(eq.update_control(&humid), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&humid, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            eq.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            Some(0.1),
            "the humid lockout holds the damper at the minimum position"
        );
        let credit_humid = eq
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(f64::NAN);
        assert!(
            credit_humid > 0.0 && credit_humid < credit_free,
            "under the humid lockout the damper's credit is the minimum \
             position's share of the free-cooling position's: {credit_humid}"
        );
        assert!(
            eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0) > 0.0,
            "the mechanical cooling runs under the humid lockout: the \
             minimum position's credit does not cover the stage load"
        );

        // The same dry-bulb one degree below the changeover with a dew
        // point below the limit: the damper opens; the edge is sharp.
        let dry = env_with_oa(26.0, 9.0, 0.005);
        let mut eq_dry = AirConditioner::new(cfg.clone());
        eq_dry.init(&cfg, &dry).unwrap();
        assert_eq!(eq_dry.update_control(&dry), OperatingMode::Cooling);
        let mut ports_dry = cooling_ports();
        eq_dry
            .step(&dry, Duration::from_secs(60), &mut ports_dry)
            .unwrap();
        assert_eq!(
            eq_dry.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            Some(1.0),
            "with the dew point below the limit the damper opens at the same \
             dry bulb the lockout held it shut"
        );
    }

    #[test]
    fn economizer_cold_lockout_holds_damper_minimum_and_runs_mechanical_cooling() {
        let cfg = economizer_ac_config(|_| {});
        let mut eq = AirConditioner::new(cfg.clone());
        // Outdoor air far below the changeover but below the -5 C floor:
        // full-open freezing air risks overcooling the zone; the lockout
        // holds the damper at the minimum with the mechanical cooling
        // running (EnergyPlus MixedAir.cc:4397: the TempLowLim gate).
        // The free-cooling reference just above the floor: the credit the
        // lockout's minimum position must sit under.
        let mut eq_free_cold = AirConditioner::new(cfg.clone());
        let milder_ref = env_with_oa(26.0, -4.5, 0.002);
        eq_free_cold.init(&cfg, &milder_ref).unwrap();
        assert_eq!(
            eq_free_cold.update_control(&milder_ref),
            OperatingMode::Cooling
        );
        let mut ports_free_cold = cooling_ports();
        eq_free_cold
            .step(&milder_ref, Duration::from_secs(60), &mut ports_free_cold)
            .unwrap();
        let credit_free_cold = eq_free_cold
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(f64::NAN);

        let cold = env_with_oa(26.0, -5.5, 0.002);
        eq.init(&cfg, &cold).unwrap();
        assert_eq!(eq.update_control(&cold), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&cold, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            eq.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            Some(0.1),
            "the cold lockout holds the damper at the minimum position"
        );
        let credit_cold = eq
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(f64::NAN);
        assert!(
            credit_cold > 0.0 && credit_cold < credit_free_cold,
            "under the cold lockout the damper's credit is the minimum \
             position's share of the free-cooling position's: {credit_cold}"
        );
        assert!(
            eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0) > 0.0,
            "the mechanical cooling runs under the cold lockout: the \
             minimum position's credit does not cover the stage load"
        );

        // One degree above the floor (still below the changeover): the
        // damper opens; the edge is sharp.
        let milder = env_with_oa(26.0, -4.5, 0.002);
        let mut eq_milder = AirConditioner::new(cfg.clone());
        eq_milder.init(&cfg, &milder).unwrap();
        assert_eq!(eq_milder.update_control(&milder), OperatingMode::Cooling);
        let mut ports_milder = cooling_ports();
        eq_milder
            .step(&milder, Duration::from_secs(60), &mut ports_milder)
            .unwrap();
        assert_eq!(
            eq_milder.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            Some(1.0),
            "above the cold floor the damper opens at the same dry bulb the \
             lockout held it shut"
        );
    }

    #[test]
    fn economizer_minimum_position_flow_never_drops_below_the_iaq_floor() {
        let cfg = economizer_ac_config(|_| {});
        let mut eq = AirConditioner::new(cfg.clone());
        // The conditions the damper walks through: warm, cool, humid and
        // cold outdoor air, the zone above setpoint throughout (the cooling
        // call active). On every cooling step the published position is one
        // of the damper's two values and the position never drops below the
        // minimum (the flow scales with the fan's duty, so the floor's
        // statement is about the damper, not the fan's on-fraction).
        let steps = [
            (26.0, 15.0, 0.008),
            (26.0, 9.0, 0.005),
            (26.0, 9.0, 0.012),
            (26.0, -5.5, 0.002),
            (25.5, 9.0, 0.005),
        ];
        for (zone_temp, outdoor, oa_w) in steps {
            let e = env_with_oa(zone_temp, outdoor, oa_w);
            eq.init(&cfg, &e).unwrap();
            if eq.update_control(&e) != OperatingMode::Cooling {
                panic!("the fixture's zone must call for cooling at {zone_temp} C");
            }
            let mut ports = cooling_ports();
            eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
            let position = eq.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION);
            let flow = eq.telemetry().get(tk::ECONOMIZER_OA_FLOW_M3_S);
            assert!(
                position.is_some_and(|p| (p - 1.0).abs() < 1e-12 || (p - 0.1).abs() < 1e-12),
                "the damper's position is one of its two values, got {position:?}"
            );
            assert!(
                position.is_some_and(|p| p >= 0.1),
                "the IAQ floor holds: the position never drops below the minimum, got {position:?}"
            );
            let duty = eq
                .telemetry()
                .get(tk::DUTY_CYCLE)
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            assert!(
                flow.is_some_and(|f| f >= 0.05 * duty - 1e-9),
                "the damper's flow is the position's flow at the fan's duty, got {flow:?}"
            );
        }
    }

    /// The economizer's published free-cooling credit and outdoor-air flow
    /// do not scale with `space_fraction`: a positive fraction delivers the
    /// same served surface as the full-fraction reference, and a zero
    /// fraction resolves to Standby with no credit and no flow.
    #[test]
    fn economizer_credit_and_oa_flow_ignore_space_fraction() {
        let cool = env_with_oa(26.0, 9.0, 0.005);
        let run = |sf: f64| {
            let cfg = ac_config_with(|typed| {
                typed.fraction_load_served = Some(sf);
                typed.crankcase_heater_w = Some(0.0);
                typed.economizer = Some(economizer_config());
            });
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &cool).unwrap();
            eq.update_control(&cool);
            let mut ports = cooling_ports();
            eq.step(&cool, Duration::from_secs(60), &mut ports).unwrap();
            (
                eq.telemetry()
                    .get(tk::ECONOMIZER_FREE_COOLING_W)
                    .unwrap_or(0.0),
                eq.telemetry()
                    .get(tk::ECONOMIZER_OA_FLOW_M3_S)
                    .unwrap_or(0.0),
            )
        };

        let (credit_full, flow_full) = run(1.0);
        assert!(
            credit_full > 0.0,
            "the fixture must apply a free-cooling credit"
        );
        assert!(flow_full > 0.0, "the fixture must pass outdoor air");
        for sf in [0.2, 0.4, 0.6] {
            let (credit, flow) = run(sf);
            assert!(
                (credit - credit_full).abs() <= 1e-6,
                "sf={sf}: the free-cooling credit must not scale with space_fraction \
                 (full={credit_full}, got={credit})"
            );
            assert!(
                (flow - flow_full).abs() <= 1e-9,
                "sf={sf}: the outdoor-air flow must not scale with space_fraction \
                 (full={flow_full}, got={flow})"
            );
        }
        let (credit_zero, flow_zero) = run(0.0);
        assert_eq!(
            credit_zero, 0.0,
            "no free-cooling credit at a zero fraction"
        );
        assert_eq!(flow_zero, 0.0, "no outdoor-air flow at a zero fraction");
    }

    #[test]
    fn economizer_free_cooling_credit_equals_the_dx_stage_load_reduction() {
        // The same unit with and without the economizer, the same env: the
        // coil's gross total with the credit plus the applied credit equals
        // the coil's gross total without it: the credit IS the stage
        // load's reduction (the mixed-air energy balance's closure against
        // the damper's outdoor-air load).
        let with_cfg = economizer_ac_config(|_| {});
        let without_cfg = ac_config_with(|typed| typed.crankcase_heater_w = Some(0.0));
        let cool = env_with_oa(26.0, 9.0, 0.005);

        let mut with = AirConditioner::new(with_cfg.clone());
        with.init(&with_cfg, &cool).unwrap();
        assert_eq!(with.update_control(&cool), OperatingMode::Cooling);
        let mut with_ports = cooling_ports();
        with.step(&cool, Duration::from_secs(60), &mut with_ports)
            .unwrap();

        let mut without = AirConditioner::new(without_cfg.clone());
        without.init(&without_cfg, &cool).unwrap();
        assert_eq!(without.update_control(&cool), OperatingMode::Cooling);
        let mut without_ports = cooling_ports();
        without
            .step(&cool, Duration::from_secs(60), &mut without_ports)
            .unwrap();

        let with_total = with
            .telemetry()
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .unwrap_or(0.0)
            + with
                .telemetry()
                .get(tk::COIL_LATENT_COOLING_W)
                .unwrap_or(0.0);
        let without_total = without
            .telemetry()
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .unwrap_or(0.0)
            + without
                .telemetry()
                .get(tk::COIL_LATENT_COOLING_W)
                .unwrap_or(0.0);
        let credit = with
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(0.0);
        assert!(
            (with_total + credit - without_total).abs() < 1e-9,
            "the stage load with the credit plus the credit equals the stage \
             load without it: {with_total} + {credit} != {without_total}"
        );
    }

    #[test]
    fn economizer_net_cooling_floor_is_counted() {
        // A small, humid load with constant outdoor air and outdoor air
        // warmer than the zone: the damper carries no free-cooling credit,
        // and its fan-power share exceeds the coil's sensible delivery, so
        // the sensible net is a heat gain the cooling category's sign rule
        // cannot carry. The floor at zero is a counted census event; latent
        // removal still belongs to both the port and CoreOutput.
        let cfg = ac_config_with(|typed| {
            typed.capacity_w = 1_000.0;
            typed.crankcase_heater_w = Some(0.0);
            let mut economizer = economizer_config();
            economizer.damper.minimum_oa_flow_m3_s = 0.6;
            economizer.damper.design_oa_flow_m3_s = 0.6;
            typed.economizer = Some(economizer);
        });
        #[cfg(feature = "observe")]
        let _ = hares_types::clamp_census::take();
        let mut eq = AirConditioner::new(cfg.clone());
        let mut hot = env_with_oa(26.0, 30.0, 0.005);
        hot.zones[0].humidity_ratio = 0.02;
        eq.init(&cfg, &hot).unwrap();
        assert_eq!(eq.update_control(&hot), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&hot, Duration::from_secs(60), &mut ports).unwrap();
        let port_sensible = ports.thermal[0].sensible_for_category(ThermalCategory::HvacCooling);
        let port_latent = ports.thermal[0].latent_for_category(ThermalCategory::HvacCooling);
        assert_eq!(
            port_sensible, 0.0,
            "the fixture must activate the sensible-cooling floor"
        );
        assert!(
            port_latent < 0.0,
            "the clamped step must still deliver latent cooling"
        );
        let port_total = port_sensible
            + ports.thermal[0].radiant_for_category(ThermalCategory::HvacCooling)
            + port_latent;
        let core_total = eq.core_output().flows.thermal_output_w.unwrap();
        assert!(
            (port_total - core_total).abs() <= 1.0_f64.max(1e-6 * port_total.abs()),
            "the floored sensible heat must not distort latent cooling in CoreOutput: \
             port={port_total}, core={core_total}"
        );
        #[cfg(feature = "observe")]
        {
            let census = hares_types::clamp_census::take();
            assert_eq!(
                census.count(hares_types::clamp_census::ClampSite::EconomizerNetCoolingFloor),
                1,
                "the net cooling's zero floor is counted at the step that applies it"
            );
            assert_eq!(
                census.total(),
                1,
                "no other clamp fires in this step, so the census names the net floor alone"
            );
        }
    }

    #[test]
    fn economizer_oa_flow_scales_with_the_control_load_fraction() {
        // The air flow the fan passes is an average over the step: the
        // controls' load fraction scales the coil's delivered capacity and
        // the fan's average power, so it scales the outdoor-air flow too.
        // The free-cooling credit is metered against that same flow, so the
        // published flow and the credit must stay one flow, one load.
        // The damper's design flow is narrowed so the outdoor air's cooling
        // stays under the coil's capacity: the credit's own cap must not
        // mask the flow it is metered against.
        let design_flow_m3_s = 0.2;
        let cfg = economizer_ac_config(|econ| {
            econ.damper.design_oa_flow_m3_s = design_flow_m3_s;
        });
        let cool = env_with_oa(26.0, 9.0, 0.005);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &cool).unwrap();
        eq.apply_signal(&ControlSignal::LoadFraction { fraction: 0.5 })
            .expect("the load-fraction signal is in contract");
        assert_eq!(eq.update_control(&cool), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&cool, Duration::from_secs(60), &mut ports).unwrap();
        let position = eq
            .telemetry()
            .get(tk::ECONOMIZER_OA_DAMPER_POSITION)
            .expect("the damper position is published");
        let duty = eq
            .telemetry()
            .get(tk::DUTY_CYCLE)
            .expect("the duty cycle is published");
        let flow = eq
            .telemetry()
            .get(tk::ECONOMIZER_OA_FLOW_M3_S)
            .expect("the damper flow is published");
        assert_eq!(position, 1.0);
        // The fan's own on-fraction is the thermostat's duty cycle; the
        // controls' half load fraction scales the average flow on top of it.
        let expected_flow = position * design_flow_m3_s * duty * 0.5;
        assert!(
            (flow - expected_flow).abs() < 1e-12,
            "the published flow must carry the load fraction: {flow} vs {expected_flow}"
        );
        let credit = eq
            .telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .expect("the free-cooling credit is published");
        let rho = hares_physics::air_properties::moist_air_density_kg_m3(101_325.0, 9.0, 0.005);
        let expected_credit =
            rho * flow * hares_physics::constants::CP_DRY_AIR_J_KG_K * (26.0 - 9.0);
        assert!(
            (credit - expected_credit).abs() <= expected_credit.abs() * 1e-12,
            "the credit must be the published flow's outdoor-air cooling: \
             {credit} vs {expected_credit}"
        );
    }

    #[test]
    fn economizer_changeover_at_the_compressor_lockout_is_a_typed_error() {
        // The compressor's OAT lockout suppresses the whole unit below its
        // floor, and the changeover opens the damper only below its own
        // setpoint. A floor at or above the changeover leaves no
        // free-cooling band: the declaration would be accepted and never
        // fire, so the config validation names both fields.
        let mut typed = ac_config().typed::<CentralAirConditionerConfig>().unwrap();
        typed.min_oat_compressor_cooling_c = Some(10.0);
        typed.economizer = Some(economizer_config());
        let err = typed
            .validate()
            .expect_err("an empty free-cooling band is rejected");
        let text = err.to_string();
        assert!(
            text.contains("changeover_setpoint_c") && text.contains("minimum-OAT"),
            "the error names the changeover and the lockout: {text}"
        );
    }

    #[test]
    fn economizer_serving_a_zone_other_than_the_indoor_zone_is_a_typed_error() {
        // The damper's outdoor-air load lands on the unit's served zone: a
        // unit declared for a zone that is not the dwelling's indoor zone
        // would mis-land it, so the init rejects the declaration with a
        // typed error naming both zones rather than run a mis-landed load.
        let mut cfg = economizer_ac_config(|_| {});
        let mut zone_map = hares_types::ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(5),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        cfg.zone_map = Some(zone_map);
        let mut eq = AirConditioner::new(cfg.clone());
        let e = env_with_oa(26.0, 9.0, 0.005);
        let err = eq
            .init(&cfg, &e)
            .expect_err("a damper serving a non-indoor zone is a declaration error");
        let text = err.to_string();
        assert!(
            text.contains("indoor zone")
                && text.contains("serves zone 1")
                && text.contains("indoor zone is 5"),
            "the error names the served and indoor zones: {text}"
        );
    }

    #[test]
    fn unconfigured_ac_carries_no_economizer_surface() {
        // The off default: no economizer keys, no damper state, the step's
        // draw the damper-free unit's own.
        let cfg = ac_config_with(|typed| typed.crankcase_heater_w = Some(0.0));
        let mut eq = AirConditioner::new(cfg.clone());
        let hot = env(26.0, 0.01, 19.0, 30.0);
        eq.init(&cfg, &hot).unwrap();
        assert_eq!(eq.update_control(&hot), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&hot, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            eq.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            None,
            "the unconfigured unit publishes no damper position: the key does \
             not exist on its surface"
        );
        assert_eq!(eq.telemetry().get(tk::ECONOMIZER_OA_FLOW_M3_S), None);
        assert_eq!(eq.telemetry().get(tk::ECONOMIZER_FREE_COOLING_W), None);
        assert!(
            !eq.descriptor()
                .telemetry_fields
                .iter()
                .any(|f| f.name == tk::ECONOMIZER_OA_DAMPER_POSITION),
            "the unconfigured unit's descriptor declares no economizer field: \
             its frames match a damper-free unit's"
        );
    }

    #[test]
    fn economizer_damper_minimum_clamped_to_design_flow_is_counted() {
        // A damper whose minimum passes more air than its design flow: the
        // minimum position clamps to the design (the damper's minimum IS
        // its full open), and the clamp is a counted census event, not a
        // silent hold.
        let cfg = economizer_ac_config(|econ| {
            econ.damper.minimum_oa_flow_m3_s = 0.8;
        });
        // The init records the clamp on this thread's per-step tally; drain
        // whatever an earlier test left so this test asserts its own firing.
        #[cfg(feature = "observe")]
        let _ = hares_types::clamp_census::take();
        let mut eq = AirConditioner::new(cfg.clone());
        let hot = env(26.0, 0.01, 19.0, 30.0);
        eq.init(&cfg, &hot).unwrap();
        assert_eq!(eq.update_control(&hot), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&hot, Duration::from_secs(60), &mut ports).unwrap();
        // Above the changeover: the damper rests at its (clamped) minimum.
        assert_eq!(
            eq.telemetry().get(tk::ECONOMIZER_OA_DAMPER_POSITION),
            Some(1.0),
            "the clamped minimum position IS the full open"
        );
        #[cfg(feature = "observe")]
        {
            let census = hares_types::clamp_census::take();
            assert_eq!(
                census.count(hares_types::clamp_census::ClampSite::EconomizerDamperLimit),
                1,
                "the minimum-above-design clamp is counted once at the init that applies it"
            );
            assert_eq!(
                census.total(),
                1,
                "no other clamp fires in this test, so the census names the damper limit alone"
            );
        }
    }

    mod hot_loop_tests;

    /// A multi-stage cooling ladder reports the full-load top stage:
    /// `resolved_parameters()` reads the stage tables' last entries, so a
    /// two-stage unit publishes its maximum delivery point rather than its
    /// Stage-0 entry point. The single-stage room AC's only stage is its
    /// top stage, so it reports its declared rating.
    #[test]
    fn resolved_cooling_parameters_report_the_top_stage() {
        let two_stage = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![6_000.0, 9_000.0]);
            typed.stage_eirs = Some(vec![0.30, 0.25]);
        });
        let mut ac = AirConditioner::new(two_stage.clone());
        let environment = env(26.0, 0.009, 18.0, 30.0);
        ac.init(&two_stage, &environment)
            .expect("the two-stage air conditioner inits");
        let value = |name: &str| {
            Equipment::resolved_parameters(&ac)
                .iter()
                .find(|parameter| parameter.name == name)
                .unwrap_or_else(|| panic!("the air conditioner must report {name}"))
                .value
        };
        assert_eq!(
            value("rated_capacity_w"),
            9_000.0,
            "a two-stage ladder must report the top stage's capacity, not Stage 0's 6_000 W"
        );
        assert_eq!(
            value("rated_eir"),
            0.25,
            "a two-stage ladder must report the top stage's EIR, not Stage 0's 0.30"
        );

        let room = room_ac_config();
        let mut room_ac = RoomAC::new(room.clone());
        room_ac
            .init(&room, &environment)
            .expect("the room AC inits");
        let value = |name: &str| {
            Equipment::resolved_parameters(&room_ac)
                .iter()
                .find(|parameter| parameter.name == name)
                .unwrap_or_else(|| panic!("the room AC must report {name}"))
                .value
        };
        assert_eq!(
            value("rated_capacity_w"),
            3_500.0,
            "the room AC's only stage is its top stage: it reports its declared rating"
        );
        assert_eq!(
            value("rated_eir"),
            10.0,
            "the room AC's only stage is its top stage: it reports its declared EIR"
        );
    }

    #[test]
    fn design_airflow_defaults_to_own_max_and_rejects_invalid_explicit_values() {
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let cfg = ac_config();
        let mut ac = AirConditioner::new(cfg.clone());
        ac.init(&cfg, &environment)
            .expect("default central AC inits");
        let own_max = ac.core.hvac.config.airflow_m3_s_per_w * 8_000.0;
        assert!(
            (ac.core.hvac.config.design_airflow_m3_s - own_max).abs() < 1e-15,
            "an absent design airflow must default to the unit's own maximum primary airflow:              expected {own_max}, got {}",
            ac.core.hvac.config.design_airflow_m3_s
        );

        for bad in [0.0, -1.0, own_max * 0.5] {
            let cfg = ac_config_with(|typed| typed.design_airflow_m3_s = Some(bad));
            let mut ac = AirConditioner::new(cfg.clone());
            let err = ac
                .init(&cfg, &environment)
                .expect_err("an invalid explicit design airflow must fail closed");
            assert!(
                err.to_string().contains("design_airflow_m3_s"),
                "the rejection must name design_airflow_m3_s: {err}"
            );
        }
        let mut typed = ac_config()
            .typed::<CentralAirConditionerConfig>()
            .expect("the test config deserializes");
        typed.design_airflow_m3_s = Some(f64::NAN);
        let err = typed
            .validate()
            .expect_err("a non-finite design airflow must fail validation");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");

        let explicit = own_max * 1.5;
        let cfg = ac_config_with(|typed| typed.design_airflow_m3_s = Some(explicit));
        let mut ac = AirConditioner::new(cfg.clone());
        ac.init(&cfg, &environment)
            .expect("an explicit design airflow above own max is accepted");
        assert_eq!(ac.core.hvac.config.design_airflow_m3_s, explicit);

        let non_monotonic = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![9_000.0, 6_000.0]);
            typed.stage_eirs = Some(vec![0.25, 0.25]);
            typed.design_airflow_m3_s = Some(7_000.0 * crate::hvac::AIRFLOW_CENTRAL_AC_M3_S_PER_W);
        });
        let mut ac = AirConditioner::new(non_monotonic.clone());
        let err = ac.init(&non_monotonic, &environment).expect_err(
            "design airflow below any primary stage's airflow must fail, not only below the final stage",
        );
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");

        let room_cfg = room_ac_config();
        let mut room = RoomAC::new(room_cfg.clone());
        room.init(&room_cfg, &environment).expect("room AC inits");
        let room_own_max = room.core.hvac.config.airflow_m3_s_per_w * 3_500.0;
        assert!(
            (room.core.hvac.config.design_airflow_m3_s - room_own_max).abs() < 1e-15,
            "the room AC's absent design airflow must default to its own maximum"
        );
        let room_typed = room_cfg
            .typed::<RoomAcConfig>()
            .expect("the room AC config deserializes");
        let bad_room = EquipmentConfig::from_typed(
            "RAC-BAD".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: Some(room_own_max * 0.5),
                ..room_typed
            },
        )
        .expect("the invalid value is finite so from_typed accepts the payload");
        let mut room = RoomAC::new(bad_room.clone());
        let err = room
            .init(&bad_room, &environment)
            .expect_err("a room AC design airflow below own max must fail closed");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");
    }

    #[test]
    fn non_monotonic_cooling_ladder_anchors_fan_power_to_primary_max() {
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let cfg = ac_config_with(|typed| {
            typed.number_of_speeds = 2;
            typed.stage_capacities_w = Some(vec![9_000.0, 6_000.0]);
            typed.stage_eirs = Some(vec![0.25, 0.25]);
            typed.fan_power_w = Some(300.0);
            typed.airflow_m3_s_per_w = Some(crate::hvac::AIRFLOW_CENTRAL_AC_M3_S_PER_W);
        });
        let mut ac = AirConditioner::new(cfg.clone());
        ac.init(&cfg, &environment)
            .expect("non-monotonic cooling ladder initializes");
        let own_max_airflow_m3_s = 9_000.0 * crate::hvac::AIRFLOW_CENTRAL_AC_M3_S_PER_W;
        assert!(
            (ac.core.hvac.config.design_airflow_m3_s - own_max_airflow_m3_s).abs() < 1e-15,
            "design airflow must anchor to the maximum stage (9 kW)"
        );
        let max_stage_fan_w = ac.core.hvac.fan_power_w(own_max_airflow_m3_s);
        assert!(
            (max_stage_fan_w - 300.0).abs() < 1e-9,
            "declared fan power must anchor to the primary-stage maximum (9 kW), not the final stage (6 kW): got {max_stage_fan_w} W"
        );
    }

    #[test]
    fn coil_entering_air_uses_the_cubic_fan_shaft_heat() {
        let own_max = 8_000.0 * crate::hvac::AIRFLOW_CENTRAL_AC_M3_S_PER_W;
        let cfg = ac_config_with(|typed| typed.design_airflow_m3_s = Some(own_max * 2.0));
        let environment = env(26.0, 0.010, 19.0, 35.0);
        let mut ac = AirConditioner::new(cfg.clone());
        ac.init(&cfg, &environment).expect("central AC inits");

        let zone = &environment.zones[0];
        let (flow_m3_s, entering_db_c) =
            ac.core
                .coil_entering_flow_and_db(8_000.0, zone, &environment);
        let fpp = ac.core.hvac.config.fan_power_w_per_m3_s;
        let design = ac.core.hvac.config.design_airflow_m3_s;
        let ratio = flow_m3_s / design;
        let cubic_fan_w = fpp * flow_m3_s * ratio * ratio;
        let rho = hares_physics::air_properties::moist_air_density_kg_m3(
            environment.weather.pressure_kpa * 1000.0,
            zone.temperature_c,
            zone.humidity_ratio.max(0.0),
        );
        let mfr = flow_m3_s * rho;
        let cp = hares_physics::psychrometrics::SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * 1000.0;
        let expected_db_c = zone.temperature_c + cubic_fan_w / (mfr * cp);
        assert!(
            (entering_db_c - expected_db_c).abs() < 1e-12,
            "coil entering air must include the cubic fan shaft heat: expected {expected_db_c},              got {entering_db_c}"
        );
        let linear_db_c = zone.temperature_c + (fpp * flow_m3_s) / (mfr * cp);
        assert!(
            (entering_db_c - linear_db_c).abs() > 1e-6,
            "the fixture must distinguish cubic fan shaft heat from linear"
        );
    }

    #[test]
    fn economizer_oa_damper_penalty_stays_linear_under_cubic_fan_law() {
        let own_max = 8_000.0 * crate::hvac::AIRFLOW_CENTRAL_AC_M3_S_PER_W;
        let cfg = ac_config_with(|typed| {
            typed.crankcase_heater_w = Some(0.0);
            typed.design_airflow_m3_s = Some(own_max * 2.0);
            typed.economizer = Some(economizer_config());
        });
        let cool = env_with_oa(26.0, 9.0, 0.005);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &cool).unwrap();
        assert_eq!(eq.update_control(&cool), OperatingMode::Cooling);
        let mut ports = cooling_ports();
        eq.step(&cool, Duration::from_secs(60), &mut ports).unwrap();

        let oa_flow = eq
            .telemetry()
            .get(tk::ECONOMIZER_OA_FLOW_M3_S)
            .expect("the economizer publishes its outdoor-air flow");
        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan power published");
        let fpp = eq.core.hvac.config.fan_power_w_per_m3_s;
        let coil_flow = eq.core.hvac.config.airflow_m3_s_per_w * 8_000.0;
        let plr = eq.core.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
        let expected = eq.core.hvac.fan_power_w(coil_flow) * plr + oa_flow * fpp;
        assert!(
            (fan_w - expected).abs() < 1e-6,
            "the economizer damper penalty must stay the linear OA flow increment: expected              {expected} W, got {fan_w} W (oa_flow={oa_flow}, plr={plr})"
        );
        let cubic_penalty = eq.core.hvac.fan_power_w(oa_flow);
        assert!(
            (oa_flow * fpp - cubic_penalty).abs() > 1.0,
            "the fixture must distinguish the linear penalty from a cubic flow term"
        );
    }
    #[test]
    fn checkpoint_version_is_pinned_at_ten() {
        assert_eq!(<AirConditioner as Equipment>::checkpoint_version(), 10);
        assert_eq!(<RoomAC as Equipment>::checkpoint_version(), 10);
        assert_eq!(AC_CHECKPOINT_VERSION, 10);
    }

    fn corrupt_ac_checkpoint(
        source: &AirConditioner,
        valid: &[u8],
        mutate: impl FnOnce(&mut AirConditionerState),
    ) -> Vec<u8> {
        let mut state: AirConditionerState = load_versioned(
            valid,
            AC_CHECKPOINT_VERSION,
            "AirConditioner",
            source.descriptor().id,
        )
        .unwrap();
        mutate(&mut state);
        try_save_versioned(&state, AC_CHECKPOINT_VERSION, "AirConditioner").unwrap()
    }

    #[test]
    fn corrupt_ac_checkpoint_is_rejected_without_mutating_state() {
        let cfg = ac_config();
        let environment = env(27.0, 0.008, 19.0, 35.0);
        let mut source = AirConditioner::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        let valid = source.save_state().unwrap();
        let corrupt = vec![
            (
                "configured band out of range",
                corrupt_ac_checkpoint(&source, &valid, |state| {
                    state.controller =
                        HvacControllerSnapshot::new(state.controller.metadata(), 0.0);
                    state.thermostat_hysteresis_c = 0.0;
                }),
            ),
            (
                "runtime event band out of range",
                corrupt_ac_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = Some(RuntimeSetpointOverride {
                        heating_c: None,
                        cooling_c: Some(24.0),
                        deadband_c: Some(0.05),
                    });
                    state.thermostat_hysteresis_c = 0.05;
                }),
            ),
            (
                "active hysteresis disagrees with restored bands",
                corrupt_ac_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = None;
                    state.thermostat_hysteresis_c = 1.5;
                }),
            ),
            (
                "event band on a release override",
                corrupt_ac_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = Some(RuntimeSetpointOverride {
                        heating_c: None,
                        cooling_c: None,
                        deadband_c: Some(2.0),
                    });
                    state.thermostat_hysteresis_c = 2.0;
                }),
            ),
            (
                "non-finite demand-response duration",
                corrupt_ac_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(f64::NAN);
                }),
            ),
            (
                "non-positive demand-response duration",
                corrupt_ac_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(0.0);
                }),
            ),
        ];

        let mut target = AirConditioner::new(cfg.clone());
        target.init(&cfg, &environment).unwrap();
        target
            .apply_hvac_controller(HvacControllerUpdate {
                smart_thermostat: Some(true),
                deadband_precision_c: Some(1.5),
                ..HvacControllerUpdate::default()
            })
            .unwrap();
        target
            .apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(300.0),
            })
            .unwrap();
        let before_state = target.save_state().unwrap();
        let before_hvac = target.core.hvac.clone();
        let before_core = target.core_output().clone();
        let before_telemetry = target.telemetry().clone();
        let before_controller = target.hvac_controller();
        let before_dr_level = target.core.dr_level;
        let before_dr_duration = target.core.dr_duration_remaining_s;

        for (label, blob) in corrupt {
            let err = target
                .load_state(&blob)
                .expect_err(&format!("{label} must be rejected"));
            assert!(
                matches!(
                    err,
                    HaresError::ThermostatBand { .. }
                        | HaresError::Equipment(_)
                        | HaresError::Control(_)
                ),
                "{label}: {err:?}"
            );
            assert_eq!(target.save_state().unwrap(), before_state, "{label}");
            assert_eq!(target.core.hvac, before_hvac, "{label}");
            assert_eq!(*target.core_output(), before_core, "{label}");
            assert_eq!(*target.telemetry(), before_telemetry, "{label}");
            assert_eq!(target.hvac_controller(), before_controller, "{label}");
            assert_eq!(target.core.dr_level, before_dr_level, "{label}");
            assert_eq!(
                target.core.dr_duration_remaining_s, before_dr_duration,
                "{label}"
            );
        }
    }

    #[test]
    fn ductless_air_conditioner_classes_reject_live_duct_sealing() {
        let environment = env(25.0, 0.008, 20.0, 30.0);
        let cfg = room_ac_config();
        let mut room = RoomAC::new(cfg.clone());
        room.init(&cfg, &environment).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            &mut room,
            "room air conditioner",
        );

        let cfg = ac_config_with(|typed| typed.system_type = Some("mini-split".to_string()));
        let mut mini = AirConditioner::new(cfg.clone());
        mini.init(&cfg, &environment).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            &mut mini,
            "mini-split air conditioner",
        );
    }

    #[test]
    fn hvac_continuity_resets_cooling_core_local_state_and_keeps_configured_bounds() {
        let environment = env(27.0, 0.010, 24.0, 35.0);
        let signal = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(26.0),
            deadband_c: Some(1.0),
        };

        macro_rules! check {
            ($label:literal, $cfg:expr, $new:expr) => {{
                let cfg = $cfg;
                let mut donor = ($new)(cfg.clone());
                donor.init(&cfg, &environment).unwrap();
                donor.apply_control(&signal).unwrap();
                let donor_setpoints = donor.thermostat_setpoint_state();
                let state = donor
                    .capture_continuity_state()
                    .expect("cooling unit captures continuity");

                let mut replacement = ($new)(cfg.clone());
                replacement.init(&cfg, &environment).unwrap();
                let core = &mut replacement.core;
                core.hvac.thermostat_fsm.min_on_time_s = 120.0;
                core.hvac.thermostat_fsm.min_off_time_s = 180.0;
                core.hvac.thermostat_fsm.mode = ThermostatMode::Cooling;
                core.hvac.runtime.duty_cycle = 0.8;
                core.hvac.runtime.ideal_capacity_request_w = Some(0.0);
                core.hvac.control.max_capacity_fraction = 0.3;
                core.operating_mode = OperatingMode::Cooling;
                core.run_time_s = 600.0;
                core.cycle_on_steps = 5;
                core.cycle_off_steps = 3;
                core.crankcase_heater_on = true;
                core.crankcase_heater_w = 50.0;
                core.last_cooling_rtf = 0.7;
                core.last_compressor_w = 1_500.0;
                core.last_nominal_draw_w = Some(2_000.0);
                core.last_adp_c = 12.5;
                core.last_bypass_factor = 0.2;
                core.cooling_oat_locked_out = true;
                core.damper_position_fraction = 0.4;
                core.economizer_oa_flow_m3_s = 0.2;
                core.economizer_free_cooling_w = 300.0;
                core.use_ideal = true;
                core.ideal_capacity_w = 2_000.0;
                core.ideal_capacity_signal_arrived = true;
                core.preview_thermostat_mode = Some(ThermostatMode::Cooling);
                core.step_cooling_call = true;
                core.ctrl_load_fraction = 0.6;
                core.ctrl_duty_cycle = 0.5;
                core.ctrl_power_limit_w = 1_000.0;
                core.ctrl_mode_override = Some(OperatingMode::Off);
                core.dr_setpoint_offset_c = 1.2;
                core.dr_load_fraction = 0.5;
                core.dr_duty_cycle = 0.5;
                core.dr_duration_remaining_s = Some(120.0);
                core.dr_level = DRLevel::Critical;
                // SHR is lazily registered at the first cooling step, so the
                // replacement's fresh telemetry omits it; register the stale
                // diagnostic explicitly to exercise the reuse reset.
                core.telemetry.insert(tk::SHR, 0.75);
                core.telemetry.set(tk::ELECTRIC_KW, 2.5);
                core.telemetry
                    .set(tk::OPERATING_MODE, OperatingMode::Cooling.as_code());
                core.telemetry.set(tk::PART_LOAD_FACTOR, 0.4);
                core.core_output.state.operating_mode = Some(OperatingMode::Cooling);
                assert_eq!(
                    core.telemetry.get(tk::SHR),
                    Some(0.75),
                    "{}: stale SHR diagnostic is registered before reuse",
                    $label
                );
                assert!(
                    core.telemetry.unknown_key_latch().is_none(),
                    "{}: fixture registers every channel without latching an unknown key: {:?}",
                    $label,
                    core.telemetry.unknown_key_latch()
                );

                replacement
                    .apply_continuity_state(&state)
                    .unwrap_or_else(|err| panic!("{}: continuity applies: {err}", $label));

                let core = &replacement.core;
                assert_eq!(
                    core.hvac.thermostat_fsm.mode,
                    ThermostatMode::Deadband,
                    "{}: thermostat mode resets",
                    $label
                );
                assert_eq!(
                    core.hvac.thermostat_fsm.min_on_time_s, 120.0,
                    "{}: configured min_on_time_s stays",
                    $label
                );
                assert_eq!(
                    core.hvac.thermostat_fsm.min_off_time_s, 180.0,
                    "{}: configured min_off_time_s stays",
                    $label
                );
                assert_eq!(
                    replacement.thermostat_setpoint_state(),
                    donor_setpoints,
                    "{}: thermostat setpoints transfer",
                    $label
                );
                assert_eq!(core.hvac.runtime.duty_cycle, 0.0, "{}", $label);
                assert!(
                    core.hvac.runtime.ideal_capacity_request_w.is_none(),
                    "{}",
                    $label
                );
                assert_eq!(core.hvac.control.max_capacity_fraction, 1.0, "{}", $label);
                assert_eq!(core.operating_mode, OperatingMode::Off, "{}", $label);
                assert_eq!(core.run_time_s, 0.0, "{}", $label);
                assert_eq!(core.cycle_on_steps, 0, "{}", $label);
                assert_eq!(core.cycle_off_steps, 0, "{}", $label);
                assert!(!core.crankcase_heater_on, "{}", $label);
                assert_eq!(core.crankcase_heater_w, 0.0, "{}", $label);
                assert_eq!(core.last_cooling_rtf, 0.0, "{}", $label);
                assert_eq!(core.last_compressor_w, 0.0, "{}", $label);
                assert_eq!(core.last_nominal_draw_w, None, "{}", $label);
                assert_eq!(core.last_adp_c, 0.0, "{}", $label);
                assert_eq!(core.last_bypass_factor, 0.0, "{}", $label);
                assert!(!core.cooling_oat_locked_out, "{}", $label);
                assert_eq!(core.damper_position_fraction, 0.0, "{}", $label);
                assert_eq!(core.economizer_oa_flow_m3_s, 0.0, "{}", $label);
                assert_eq!(core.economizer_free_cooling_w, 0.0, "{}", $label);
                assert!(!core.use_ideal, "{}", $label);
                assert_eq!(core.ideal_capacity_w, 0.0, "{}", $label);
                assert!(!core.ideal_capacity_signal_arrived, "{}", $label);
                assert_eq!(core.preview_thermostat_mode, None, "{}", $label);
                assert!(!core.step_cooling_call, "{}", $label);
                assert_eq!(core.ctrl_load_fraction, 1.0, "{}", $label);
                assert_eq!(core.ctrl_duty_cycle, 1.0, "{}", $label);
                assert_eq!(core.ctrl_power_limit_w, f64::INFINITY, "{}", $label);
                assert_eq!(core.ctrl_mode_override, None, "{}", $label);
                assert_eq!(core.dr_setpoint_offset_c, 0.0, "{}", $label);
                assert_eq!(core.dr_load_fraction, 1.0, "{}", $label);
                assert_eq!(core.dr_duty_cycle, 1.0, "{}", $label);
                assert_eq!(core.dr_duration_remaining_s, None, "{}", $label);
                assert_eq!(core.dr_level, DRLevel::Normal, "{}", $label);
                assert_eq!(
                    core.telemetry.get(tk::SHR),
                    None,
                    "{}: stale SHR diagnostic unregisters on reuse",
                    $label
                );
                assert_eq!(core.telemetry.get(tk::ELECTRIC_KW), Some(0.0), "{}", $label);
                assert_eq!(
                    core.telemetry.get(tk::OPERATING_MODE),
                    Some(OperatingMode::Off.as_code()),
                    "{}",
                    $label
                );
                assert_eq!(
                    core.telemetry.get(tk::PART_LOAD_FACTOR),
                    Some(1.0),
                    "{}",
                    $label
                );
                assert_eq!(
                    core.telemetry.get(tk::COOLING_SETPOINT_C),
                    Some(26.0),
                    "{}",
                    $label
                );
                assert_eq!(
                    core.core_output.state.operating_mode,
                    Some(OperatingMode::Off),
                    "{}",
                    $label
                );
                assert_eq!(
                    core.core_output.state.setpoint_c,
                    Some(core.hvac.effective_setpoints().cooling_c),
                    "{}",
                    $label
                );
                hares_types::validate_core_contract(
                    replacement.descriptor(),
                    replacement.core_output(),
                    &mut Vec::new(),
                )
                .unwrap_or_else(|err| panic!("{}: core contract: {err}", $label));
            }};
        }
        check!("Air Conditioner", ac_config(), AirConditioner::new);
        check!("Room AC", room_ac_config(), RoomAC::new);
    }
}

#[cfg(test)]
mod dr_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, DRLevel, EnvironmentState, GridState, HumidityAccumulator, PortSlots,
        ThermalAccumulator, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::AirConditioner;
    use crate::{
        CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig, HvacSetpointConfig,
    };

    /// Zone above cooling setpoint, suitable for triggering active cooling.
    fn hot_env(zone_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.010,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 35.0,
                outdoor_humidity_ratio: 0.012,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn hot_env_at_time(zone_temp_c: f64, second: i64) -> EnvironmentState {
        EnvironmentState {
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid")
                + ChronoDuration::seconds(second),
            ..hot_env(zone_temp_c)
        }
    }

    fn base_config() -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 8_000.0,
                eir: 3.412_141_633 / 0.33,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(hares_types::MIN_THERMOSTAT_BAND_C),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
                fraction_load_served: None,
                crankcase_heater_w: Some(100.0),
                crankcase_heater_threshold_c: Some(12.8),
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[1,0,0,0,0,0]".into(),
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), "[1,0,0,0,0,0]".into());
        cfg
    }

    fn make_ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        }
    }

    /// Run one full control+step cycle. Returns electric_w.
    fn step_once(eq: &mut AirConditioner, env: &EnvironmentState) -> f64 {
        let mut ports = make_ports();
        eq.update_control(env);
        eq.step(env, Duration::from_secs(60), &mut ports).unwrap();
        eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0)
    }

    // DR Moderate: cooling setpoint offset = +1°C → unit turns off when zone is between
    // the original and the DR-shifted setpoint.
    #[test]
    fn dr_moderate_shifts_cooling_setpoint_up() {
        let cfg = base_config();
        // Zone at 24.5°C: above base setpoint (24°C) so AC runs normally.
        // After DR Moderate (+1°C), effective setpoint = 25°C > 24.5°C → AC turns off.
        let environment = hot_env(24.5);

        // Baseline: without DR, AC should be cooling.
        let mut eq_base = AirConditioner::new(cfg.clone());
        eq_base.init(&cfg, &environment).unwrap();
        let kw_no_dr = step_once(&mut eq_base, &environment);
        assert!(kw_no_dr > 0.0, "AC must be active without DR at 24.5°C");

        // With DR Moderate: effective setpoint raised to 25°C; zone 24.5°C < 25°C → no cooling.
        let mut eq_dr = AirConditioner::new(cfg.clone());
        eq_dr.init(&cfg, &environment).unwrap();
        eq_dr
            .apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::Moderate,
                duration_s: None,
            })
            .unwrap();
        let kw_with_dr = step_once(&mut eq_dr, &environment);
        assert!(
            kw_with_dr < kw_no_dr,
            "DR Moderate must eliminate cooling demand when zone is between original and DR setpoint; baseline={kw_no_dr:.4} kW, dr={kw_with_dr:.4} kW"
        );
    }

    // DR Critical: load_fraction = 0.5, output must be halved vs the Critical-free run.
    #[test]
    fn dr_critical_reduces_load_fraction() {
        let cfg = base_config();
        // Zone far above both base (24°C) and critical-adjusted (27°C) setpoints.
        let environment = hot_env(32.0);

        let mut eq_base = AirConditioner::new(cfg.clone());
        eq_base.init(&cfg, &environment).unwrap();
        let kw_full = step_once(&mut eq_base, &environment);

        let mut eq_dr = AirConditioner::new(cfg.clone());
        eq_dr.init(&cfg, &environment).unwrap();
        eq_dr
            .apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::Critical,
                duration_s: None,
            })
            .unwrap();
        let kw_dr = step_once(&mut eq_dr, &environment);

        assert!(kw_full > 0.0, "baseline must draw power");
        assert!(kw_dr > 0.0, "DR Critical must not completely shut off");
        // DR Critical sets dr_load_fraction=0.5, so power must be ≈ half.
        // Allow 15% tolerance for cooling setpoint offset effects on load selection.
        let ratio = kw_dr / kw_full;
        assert!(
            ratio < 0.6,
            "DR Critical load_fraction=0.5 must reduce power by ≥40%; ratio={ratio:.3}"
        );
    }

    // GridEmergency: dr_load_fraction=0 → full shed → zero output.
    #[test]
    fn dr_grid_emergency_forces_equipment_off() {
        let cfg = base_config();
        let environment = hot_env(30.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();
        let kw = step_once(&mut eq, &environment);
        assert_eq!(kw, 0.0, "GridEmergency must force zero output");
    }

    // Normal after Critical: all overrides cleared, setpoint_offset=0, fractions=1.
    #[test]
    fn dr_normal_clears_all_overrides() {
        let cfg = base_config();
        let environment = hot_env(32.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Apply Critical DR first.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: None,
        })
        .unwrap();
        let kw_critical = step_once(&mut eq, &environment);

        // Now clear with Normal.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Normal,
            duration_s: None,
        })
        .unwrap();
        let kw_normal = step_once(&mut eq, &environment);

        assert!(kw_critical > 0.0, "Critical must allow some output");
        // After Normal, output must recover toward the baseline (unrestricted) level.
        assert!(
            kw_normal > kw_critical,
            "Normal must clear DR load reduction; normal={kw_normal:.4}, critical={kw_critical:.4}"
        );
    }

    // DR with duration_s: auto-reverts to Normal after the duration elapses.
    // The AC's update_control decrements dr_duration_remaining_s by time_res (1 min = 60 s)
    // each call. DR persists while remaining > 0 and auto-reverts when it reaches <= 0.
    #[test]
    fn dr_duration_auto_reverts() {
        let cfg = base_config();
        let env_t0 = hot_env_at_time(28.0, 0);
        let env_t60 = hot_env_at_time(28.0, 60);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env_t0).unwrap();

        // GridEmergency for 120 s (two 60-s steps); time_res = 1 min = 60 s.
        // The countdown advances once per step, in step(): the event sheds
        // exactly its two named steps and the unit recovers on the third.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(120.0),
        })
        .unwrap();

        // Step at t=0: the countdown advances 120→60 s (still active) → off.
        let kw_during = step_once(&mut eq, &env_t0);
        assert_eq!(
            kw_during, 0.0,
            "GridEmergency must shed load while duration active"
        );

        // Step at t=60: the countdown advances 60→0 s and reverts, but the
        // step's control already ran with the event active → off. The shed
        // covers the event's second named step.
        let kw_during_second = step_once(&mut eq, &env_t60);
        assert_eq!(
            kw_during_second, 0.0,
            "the event's second named step stays shed: the duration is the \
             duration the signal named"
        );

        // Step at t=120: the event is over → AC can cool.
        let env_t120 = hot_env_at_time(28.0, 120);
        let kw_after = step_once(&mut eq, &env_t120);
        assert!(
            kw_after > 0.0,
            "After DR duration expires, AC must recover; kw_after={kw_after}"
        );
    }

    // DutyCycle 0.5: output approximately halved vs duty_cycle=1.
    #[test]
    fn duty_cycle_scales_cooling_output() {
        let cfg = base_config();
        let environment = hot_env(30.0);

        let mut eq_full = AirConditioner::new(cfg.clone());
        eq_full.init(&cfg, &environment).unwrap();
        let kw_full = step_once(&mut eq_full, &environment);

        let mut eq_half = AirConditioner::new(cfg.clone());
        eq_half.init(&cfg, &environment).unwrap();
        eq_half
            .apply_control(&ControlSignal::DutyCycle {
                on_fraction: 0.5,
                period_s: None,
                component: None,
            })
            .unwrap();
        let kw_half = step_once(&mut eq_half, &environment);

        assert!(kw_full > 0.0, "full duty must draw power");
        assert!(kw_half > 0.0, "half duty must draw power");
        let ratio = kw_half / kw_full;
        assert!(
            (ratio - 0.5).abs() < 0.1,
            "DutyCycle 0.5 must halve output ±10%; ratio={ratio:.3}"
        );
    }

    // LoadFraction 0.0: forces AC off for that step.
    // The signal is one-step transient, but it survives update_control and clears
    // at the end of step().
    #[test]
    fn load_fraction_zero_forces_off() {
        let cfg = base_config();
        let environment = hot_env(30.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // update_control determines thermostat mode first (sets operating_mode = Cooling).
        eq.update_control(&environment);
        // Applying after update_control still affects the current step.
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        let mut ports = make_ports();
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let kw = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert_eq!(kw, 0.0, "LoadFraction 0.0 must force zero output this step");
    }

    // LoadFraction is transient for one step. The next step restores the default
    // unless the control is re-applied.
    #[test]
    fn load_fraction_resets_each_step() {
        let cfg = base_config();
        let environment = hot_env(30.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Step 1: update_control → apply LoadFraction=0 → step → must be off.
        eq.update_control(&environment);
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        let mut ports1 = make_ports();
        eq.step(&environment, Duration::from_secs(60), &mut ports1)
            .unwrap();
        let kw_step1 = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert_eq!(kw_step1, 0.0, "step 1 with LoadFraction=0 must be off");

        // Step 2: no signal reapplied → AC runs again.
        let kw_step2 = step_once(&mut eq, &environment);
        assert!(
            kw_step2 > 0.0,
            "step 2 must recover after transient LoadFraction reset; got {kw_step2}"
        );
    }

    // PowerLimit clamps electrical draw and scales thermal proportionally.
    #[test]
    fn power_limit_clamps_electric_draw() {
        let cfg = base_config();
        // Zone well above setpoint to drive full AC output.
        let environment = hot_env(30.0);

        let mut eq_unlimited = AirConditioner::new(cfg.clone());
        eq_unlimited.init(&cfg, &environment).unwrap();
        let kw_unlimited = step_once(&mut eq_unlimited, &environment);

        // Set limit well below expected draw. The signal carries kW until
        // the control-layer commit; the W-intent limit converts once.
        let limit_w = (kw_unlimited * 0.5).max(0.1);
        let mut eq_limited = AirConditioner::new(cfg.clone());
        eq_limited.init(&cfg, &environment).unwrap();
        eq_limited
            .apply_control(&ControlSignal::PowerLimit {
                max_power_w: limit_w / 1000.0,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        let kw_limited = step_once(&mut eq_limited, &environment);

        assert!(
            kw_unlimited > limit_w,
            "unlimited draw must exceed limit for this test to be meaningful"
        );
        assert!(
            kw_limited <= limit_w + 1e-9,
            "PowerLimit must clamp electric draw: limited={kw_limited:.4}, limit={limit_w:.4}"
        );
        assert!(
            kw_limited > 0.0,
            "PowerLimit must not zero out the equipment"
        );
    }

    /// The assembled base under an active power limit: the limit acts on the
    /// rated composition before the voltage response multiplies it, so the
    /// reference-voltage draw for that state is the capped draw, not the
    /// nameplate rating. The aggregate's weight must be that capped base (the
    /// draw the same limited unit takes at 1.0 pu) and its response the capped
    /// composition's blend: a base of the uncapped rating would divide the
    /// capped draw by a reference the limit never let the unit reach.
    #[test]
    fn power_limited_moment_reports_the_capped_reference_draw() {
        let cfg = base_config();
        let environment = hot_env(30.0);

        let mut eq_unlimited = AirConditioner::new(cfg.clone());
        eq_unlimited.init(&cfg, &environment).unwrap();
        let unlimited_w = step_once(&mut eq_unlimited, &environment);
        // Half the unlimited draw, in watts (the signal and the stored field
        // are watts: `apply_signal` assigns `max_power_w` to
        // `ctrl_power_limit_w`, which the step compares against the electric
        // draw).
        let limit_w = 0.5 * unlimited_w;

        let run = |voltage_pu: f64| -> AirConditioner {
            let mut env_run = hot_env(30.0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w: limit_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
            let mut ports = make_ports();
            eq.update_control(&env_run);
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq
        };
        let draw = |eq: &AirConditioner| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the unit must report its draw, got {other:?}"),
        };

        let nominal_unit = run(1.0);
        let sag_unit = run(0.5);
        let nominal_w = draw(&nominal_unit);
        assert!(
            unlimited_w > limit_w,
            "fixture: the limit must bind ({unlimited_w} W unlimited)"
        );
        assert!(
            (nominal_w - limit_w).abs() < 1e-9,
            "fixture: at the reference voltage the capped draw is the limit \
             ({limit_w} W), got {nominal_w}"
        );

        let reported_nominal = sag_unit
            .nominal_electric_draw_w()
            .expect("the stepped unit drew power");
        assert!(
            (reported_nominal - nominal_w).abs() < 1e-6 * nominal_w,
            "the base must be the capped reference draw {nominal_w}, got \
             {reported_nominal} (the uncapped rating is {unlimited_w})"
        );

        // The response: the capped composition's components evaluate their own
        // rows (compressor 1.6 x 0.25 - 2.69 x 0.5 + 2.09 = 1.145, blower
        // 0.26 x 0.25 + 0.9 x 0.5 - 0.16 = 0.355).
        let component_w = |eq: &AirConditioner, key: &str| {
            let w = eq.telemetry().get(key).unwrap_or(f64::NAN);
            assert!(w.is_finite(), "fixture: {key} must be finite");
            w
        };
        let compressor_n = component_w(&nominal_unit, tk::COMPRESSOR_KW);
        let fan_n = component_w(&nominal_unit, tk::FAN_KW);
        assert!(compressor_n > 0.0 && fan_n > 0.0, "fixture: both run");
        let m_compressor: f64 = 1.6 * 0.25 - 2.69 * 0.5 + 2.09;
        let m_fan: f64 = 0.26 * 0.25 + 0.9 * 0.5 - 0.16;
        let expected_response =
            (compressor_n * m_compressor + fan_n * m_fan) / (compressor_n + fan_n);
        let response = draw(&sag_unit) / reported_nominal;
        assert!(
            (response - expected_response).abs() < 1e-9,
            "the response must be the capped composition's blend \
             {expected_response}, got {response}"
        );
    }

    /// A pin over the composed partial-load state (green at the parent and
    /// the tip): the step's effective load (the duty cycle, load fraction
    /// and DR factors composing one scalar) acts on the rated composition
    /// before the voltage response multiplies it, so the reported base is
    /// the duty-averaged reference draw -- the draw the same half-fractioned
    /// state takes at 1.0 pu -- not the nameplate rating. A nameplate base
    /// would publish duty x blend as the response, conflating the control
    /// state with the voltage response; the row-scaled un-scale would
    /// publish the compressor row alone. The load fraction is the one
    /// driven here; the other factors flow through the same scalar.
    #[test]
    fn load_fractioned_moment_reports_the_duty_averaged_reference_draw() {
        let cfg = base_config();
        let environment = hot_env(30.0);

        let mut eq_full = AirConditioner::new(cfg.clone());
        eq_full.init(&cfg, &environment).unwrap();
        let full_w = step_once(&mut eq_full, &environment);

        let run = |voltage_pu: f64, fraction: f64| -> AirConditioner {
            let mut env_run = hot_env(30.0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            // The load fraction is a one-step multiplier: applied before
            // each run's step, consumed by it.
            eq.apply_control(&ControlSignal::LoadFraction { fraction })
                .unwrap();
            let mut ports = make_ports();
            eq.update_control(&env_run);
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq
        };
        let draw = |eq: &AirConditioner| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the unit must report its draw, got {other:?}"),
        };

        let nominal_unit = run(1.0, 0.5);
        let sag_unit = run(0.5, 0.5);
        let nominal_w = draw(&nominal_unit);
        // The fixture discriminates: the crankcase heater is off at 30 C, so
        // the half-fractioned state's reference draw is exactly half the
        // full composition's.
        assert!(
            (nominal_w - 0.5 * full_w).abs() < 1e-6 * full_w,
            "fixture: the half-fractioned reference draw must be half the \
             full draw ({}, half of {full_w}), got {nominal_w}",
            0.5 * full_w
        );

        let reported_nominal = sag_unit
            .nominal_electric_draw_w()
            .expect("the stepped unit drew power");
        assert!(
            (reported_nominal - nominal_w).abs() < 1e-6 * nominal_w,
            "the base must be the duty-averaged reference draw {nominal_w} \
             (the half-fractioned state's own 1.0 pu draw), got \
             {reported_nominal}; the nameplate rating is {full_w}"
        );

        // The response: the partial composition's components evaluate their
        // own rows (compressor 1.6 x 0.25 - 2.69 x 0.5 + 2.09 = 1.145,
        // blower 0.26 x 0.25 + 0.9 x 0.5 - 0.16 = 0.355). A nameplate base
        // would halve this blend; the row-scaled un-scale would answer the
        // compressor row alone.
        let component_w = |eq: &AirConditioner, key: &str| {
            let w = eq.telemetry().get(key).unwrap_or(f64::NAN);
            assert!(w.is_finite(), "fixture: {key} must be finite");
            w
        };
        let compressor_n = component_w(&nominal_unit, tk::COMPRESSOR_KW);
        let fan_n = component_w(&nominal_unit, tk::FAN_KW);
        assert!(compressor_n > 0.0 && fan_n > 0.0, "fixture: both run");
        let m_compressor: f64 = 1.6 * 0.25 - 2.69 * 0.5 + 2.09;
        let m_fan: f64 = 0.26 * 0.25 + 0.9 * 0.5 - 0.16;
        let expected_response =
            (compressor_n * m_compressor + fan_n * m_fan) / (compressor_n + fan_n);
        let response = draw(&sag_unit) / reported_nominal;
        assert!(
            (response - expected_response).abs() < 1e-9,
            "the response must be the partial composition's blend \
             {expected_response}, got {response}"
        );
        assert!(
            (response - 0.5 * expected_response).abs() > 0.1,
            "the response must not carry the duty factor ({response} is a \
             nameplate base's duty-carrying answer; the base already holds \
             the composition)"
        );

        // The composition's other edge: a fully-cycled-off fraction draws
        // nothing, so the step reports no base at all. The aggregate then
        // rosters the moment's zero weight (the P2 class), never a stale or
        // nameplate base for a load the control turned off.
        let off = run(0.5, 0.0);
        assert_eq!(
            draw(&off),
            0.0,
            "fixture: a zero load fraction draws nothing (the crankcase \
             heater is off at 30 C)"
        );
        assert_eq!(
            off.nominal_electric_draw_w(),
            None,
            "a step that drew nothing reports no assembled base"
        );
    }
}

#[cfg(test)]
mod crankcase_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        EnvironmentState, GridState, HumidityAccumulator, PortSlots, ThermalAccumulator,
        WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::AirConditioner;
    use crate::{
        CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig, HvacSetpointConfig,
    };

    fn env(
        zone_temp_c: f64,
        humidity_ratio: f64,
        _wet_bulb_c: f64,
        outdoor_c: f64,
    ) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_c,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn ac_config() -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 8_000.0,
                eir: 3.412_141_633 / 0.33,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
                fraction_load_served: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[1,0,0,0,0,0]".into(),
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), "[1,0,0,0,0,0]".into());
        cfg
    }

    fn cold_env(outdoor_c: f64, zone_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_c,
                outdoor_humidity_ratio: 0.003,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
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
                .unwrap()
                .with_ymd_and_hms(2026, 1, 15, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn base_config() -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 8_000.0,
                eir: 3.412_141_633 / 0.33,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(26.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(hares_types::MIN_THERMOSTAT_BAND_C),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
                fraction_load_served: None,
                crankcase_heater_w: Some(100.0),
                crankcase_heater_threshold_c: Some(12.8),
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[1,0,0,0,0,0]".into(),
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), "[1,0,0,0,0,0]".into());
        cfg
    }

    fn base_config_with(mutator: impl FnOnce(&mut CentralAirConditionerConfig)) -> EquipmentConfig {
        let mut typed = base_config()
            .typed::<CentralAirConditionerConfig>()
            .unwrap();
        mutator(&mut typed);
        let mut cfg =
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed)
                .unwrap();
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[1,0,0,0,0,0]".into(),
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), "[1,0,0,0,0,0]".into());
        cfg
    }

    fn step_ac_off(cfg: &EquipmentConfig, outdoor_c: f64) -> f64 {
        let mut eq = AirConditioner::new(cfg.clone());
        let e = cold_env(outdoor_c, 20.0); // zone below cooling setpoint (26 C) - AC Off
        eq.init(cfg, &e).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
        eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0)
    }

    // Test 1: Standalone AC crankcase power = rated when cooling RTF=0 and OAT < threshold
    #[test]
    fn standalone_ac_crankcase_full_power_when_off_and_cold() {
        let cfg = base_config();
        let w = step_ac_off(&cfg, 5.0);
        // 100 W rated, fully off (RTF=0) -> crankcase = 100 W
        assert!(
            (w - 100.0).abs() < 1e-6,
            "expected 100 W crankcase, got {w}"
        );
    }

    /// Per-component reactive: crankcase-only standby (unit off, cold OAT)
    /// draws real power through the purely resistive crankcase heater
    /// (pf 1.0), so Q must be exactly zero — the old folded pf 0.96 wrongly
    /// assigned the compressor pf to this resistive draw.
    #[test]
    fn crankcase_only_standby_produces_zero_reactive_power() {
        let cfg = base_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = cold_env(5.0, 20.0); // off (zone below setpoint), cold OAT
        eq.init(&cfg, &e).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
        let p_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(p_w > 0.0, "crankcase heater must draw real power");
        assert_eq!(
            ports.electrical.reactive_power_var, 0.0,
            "resistive crankcase draw must produce zero Q"
        );
        assert_eq!(
            eq.core_output().flows.reactive_power_var,
            Some(0.0),
            "CoreOutput Q must be Some(0.0) on crankcase-only standby"
        );
    }

    // Test 2: Standalone AC crankcase power = 0 when OAT >= threshold
    #[test]
    fn standalone_ac_no_crankcase_when_warm() {
        let cfg = base_config();
        let kw = step_ac_off(&cfg, 15.0); // 15.0 >= 12.8 threshold
        assert_eq!(kw, 0.0, "no crankcase power above OAT threshold, got {kw}");
    }

    // Test 3: Crankcase power scales with the cooling coil's runtime fraction
    #[test]
    fn crankcase_uses_the_cooling_rtf() {
        let cfg = base_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = cold_env(5.0, 20.0);
        eq.init(&cfg, &e).unwrap();
        // cooling_rtf=0.3 -> power = 100*(1-0.3)=70 W
        let w = eq.crankcase_heater_power(5.0, 0.3);
        assert!((w - 70.0).abs() < 1e-6, "expected 70 W, got {w}");
    }

    // Test 4: Cooling mode active (RTF=0.6) -> crankcase = rated * 0.4
    #[test]
    fn cooling_active_reduces_crankcase_proportionally() {
        let cfg = base_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = cold_env(5.0, 20.0);
        eq.init(&cfg, &e).unwrap();
        // cooling_rtf=0.6 -> power = 100*(1-0.6)=40 W
        let w = eq.crankcase_heater_power(5.0, 0.6);
        assert!((w - 40.0).abs() < 1e-6, "expected 40 W, got {w}");
    }

    // Test 6: Cooling coil off -> full crankcase power
    #[test]
    fn cooling_off_gives_full_crankcase_power() {
        let cfg = base_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = cold_env(5.0, 20.0);
        eq.init(&cfg, &e).unwrap();
        let w = eq.crankcase_heater_power(5.0, 0.0);
        assert!((w - 100.0).abs() < 1e-6, "expected 100 W, got {w}");
    }

    // Test 8: Temperature curve modifies capacity correctly
    #[test]
    fn crankcase_capacity_curve_scales_rated_power() {
        // Curve: effective = rated * (1.0 + 0.1*T + 0.0*T^2); at T=5C: multiplier=1.5
        let cfg = base_config_with(|typed| {
            typed.crankcase_capacity_curve_coeffs = Some([1.0, 0.1, 0.0]);
        });
        let mut eq = AirConditioner::new(cfg.clone());
        let e = cold_env(5.0, 20.0);
        eq.init(&cfg, &e).unwrap();
        // crankcase_heater_power: rated=100 W * curve(5C)=1.5 * (1-0.0) = 150 W
        let w = eq.crankcase_heater_power(5.0, 0.0);
        assert!(
            (w - 150.0).abs() < 1e-6,
            "expected 150 W with curve at T=5C, got {w}"
        );
    }

    // Test 9: Crankcase power included in total electric consumption telemetry
    #[test]
    fn crankcase_power_in_electric_kw_telemetry() {
        let cfg = base_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let e = cold_env(5.0, 20.0); // cold outdoor, zone below setpoint -> AC off
        eq.init(&cfg, &e).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let port_w = ports.electrical.net_active_w();
        // Crankcase (0.10 kW = 100 W) must appear in both telemetry and port contribution.
        assert!(
            (electric_w - 100.0).abs() < 1e-6,
            "telemetry electric_w must equal the crankcase rated 100 W, got {electric_w}"
        );
        assert!(
            (port_w - 100.0).abs() < 1.0,
            "port electrical draw must equal crankcase rated 100 W (0.10 kW), got {port_w}"
        );
    }

    #[test]
    fn standalone_ac_has_no_heat_pump_companion_identity() {
        let eq = AirConditioner::new(ac_config());

        assert_eq!(Equipment::compressor_pair_id(&eq), None);
        assert_eq!(Equipment::cooling_min_oat_c(&eq), None);
    }

    #[test]
    fn standalone_central_ac_direct_default_threshold_is_12_8_c() {
        let cfg = ac_config(); // crankcase_heater_w and threshold both None
        assert!(
            (step_ac_off(&cfg, 12.79) - 50.0).abs() < 1e-6,
            "just below the 12.8 C direct default threshold the 50 W heater must draw"
        );
        assert_eq!(
            step_ac_off(&cfg, 12.8),
            0.0,
            "at the 12.8 C direct default threshold the heater must be off"
        );
    }

    #[test]
    fn last_cooling_rtf_reflects_power_limit_thermal_ratio() {
        use hares_types::ControlSignal;

        let cfg = base_config(); // 100 W crankcase heater, 12.8 C threshold
        let e = env(28.0, 0.010, 20.0, 5.0); // cooling at cold OAT, crankcase overlaps

        let run = |power_limit_w: Option<f64>| {
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &e).unwrap();
            if let Some(max_power_w) = power_limit_w {
                eq.apply_control(&ControlSignal::PowerLimit {
                    max_power_w,
                    ramp_rate_w_per_s: None,
                })
                .unwrap();
            }
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.update_control(&e);
            eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
            (
                eq.last_cooling_rtf(),
                eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0),
                eq.telemetry().get(tk::CRANKCASE_KW).unwrap_or(0.0),
                eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0)
                    + eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0),
            )
        };

        let (base_rtf, base_electric, base_crankcase, base_components) = run(None);
        assert!(
            base_rtf > 0.0,
            "fixture: the cooling call must run the compressor; rtf={base_rtf}"
        );
        assert!(
            base_crankcase.abs() < 1e-9,
            "fixture: full compressor runtime leaves no crankcase draw; got {base_crankcase}"
        );
        assert!(base_components > 0.0);

        let half_limit = base_components * 0.5;
        let (capped_rtf, capped_electric, capped_crankcase, capped_components) =
            run(Some(half_limit));
        let expected_rtf = base_rtf * 0.5;
        assert!(
            (capped_rtf - expected_rtf).abs() < 1e-9,
            "last_cooling_rtf must include the PowerLimit thermal ratio: got {capped_rtf}, expected {expected_rtf}"
        );
        assert!(
            (capped_components - half_limit).abs() < 1e-6,
            "PowerLimit must cap the compressor-plus-fan components: got {capped_components}, expected {half_limit}"
        );
        assert!(
            (capped_crankcase - 100.0 * (1.0 - expected_rtf)).abs() < 1e-6,
            "crankcase draw must see the post-PowerLimit RTF: got {capped_crankcase}"
        );
        assert!(
            (capped_electric - (capped_components + capped_crankcase)).abs() < 1e-6,
            "electric total must include the crankcase draw above the capped components: electric={capped_electric}"
        );
        let _ = base_electric;
    }

    #[test]
    fn economizer_free_cooling_reports_post_economizer_compressor_rtf_and_crankcase_draw() {
        let make_econ_ac = |design_oa_flow_m3_s: f64| {
            let typed: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
                "zone_id": 1,
                "capacity_w": 8_000.0,
                "eir": 0.33,
                "shr": 0.75,
                "number_of_speeds": 1,
                "airflow_m3_s_per_w": crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W,
                "setpoint": { "cooling_setpoint_c": 24.0, "heating_setpoint_c": 18.0 },
                "hysteresis_c": 1.0,
                "economizer": {
                    "changeover_setpoint_c": 12.0,
                    "damper": {
                        "minimum_oa_flow_m3_s": 0.05,
                        "design_oa_flow_m3_s": design_oa_flow_m3_s,
                        "max_oa_dew_point_c": 30.0,
                        "min_oa_temp_c": -20.0
                    }
                }
            }))
            .expect("typed central AC economizer config deserializes");
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed)
                .unwrap()
        };

        // OAT 9 C is below both the standalone central-AC crankcase threshold
        // (12.8 C) and the economizer changeover (12 C).
        let environment = env(26.0, 0.005, 6.0, 9.0);

        // Full economizer coverage: compressor stays off, so delivered RTF
        // must be 0 and the crankcase heater must draw its rated 50 W.
        let full_cfg = make_econ_ac(0.5);
        let mut full_eq = AirConditioner::new(full_cfg.clone());
        full_eq.init(&full_cfg, &environment).unwrap();
        assert_eq!(
            full_eq.update_control(&environment),
            hares_types::OperatingMode::Cooling,
            "the zone must call for cooling"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        full_eq
            .step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            full_eq.telemetry().get(tk::COMPRESSOR_KW),
            Some(0.0),
            "full economizer coverage must leave the compressor off"
        );
        assert_eq!(
            full_eq.last_cooling_rtf(),
            0.0,
            "delivered compressor RTF must be 0 when the economizer covers the entire DX load"
        );
        assert_eq!(
            full_eq.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "published runtime fraction must be 0 when the compressor is off"
        );
        assert_eq!(
            full_eq.telemetry().get(tk::CRANKCASE_KW),
            Some(50.0),
            "with the compressor off below 12.8 C OAT, the crankcase heater must draw 50 W"
        );

        // Partial economizer coverage: compressor runs for only the residual
        // DX fraction, so RTF is reduced and the crankcase heater draws the
        // complementary off-time share.
        let partial_cfg = make_econ_ac(0.1);
        let mut partial_eq = AirConditioner::new(partial_cfg.clone());
        partial_eq.init(&partial_cfg, &environment).unwrap();
        assert_eq!(
            partial_eq.update_control(&environment),
            hares_types::OperatingMode::Cooling
        );
        let mut partial_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        partial_eq
            .step(&environment, Duration::from_secs(60), &mut partial_ports)
            .unwrap();
        let partial_comp_w = partial_eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let partial_rtf = partial_eq.last_cooling_rtf();
        let partial_crankcase_w = partial_eq.telemetry().get(tk::CRANKCASE_KW).unwrap_or(0.0);
        assert!(
            partial_comp_w > 0.0,
            "partial economizer coverage must still run the compressor"
        );
        assert!(
            partial_rtf > 0.0 && partial_rtf < 0.99,
            "partial economizer coverage must reduce delivered compressor RTF below 1.0: got {partial_rtf}"
        );
        assert!(
            (partial_crankcase_w - 50.0 * (1.0 - partial_rtf)).abs() < 1e-6,
            "partial economizer crankcase draw must match 50 * (1 - rtf): got {partial_crankcase_w} W for rtf={partial_rtf}"
        );
    }

    #[test]
    fn load_state_clears_transient_crankcase_draw_and_delivered_rtf() {
        let cfg = base_config();
        let warm = cold_env(20.0, 20.0);
        let mut source = AirConditioner::new(cfg.clone());
        source.init(&cfg, &warm).unwrap();
        source.update_control(&warm);
        let mut source_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        source
            .step(&warm, Duration::from_secs(60), &mut source_ports)
            .unwrap();
        let checkpoint = source.save_state().unwrap();

        let cold = cold_env(5.0, 20.0);
        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &cold).unwrap();
        restored.update_control(&cold);
        let mut restored_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        restored
            .step(&cold, Duration::from_secs(60), &mut restored_ports)
            .unwrap();
        assert_eq!(restored.telemetry().get(tk::CRANKCASE_KW), Some(100.0));

        let cooling = env(28.0, 0.010, 20.0, 5.0);
        restored.update_control(&cooling);
        restored
            .step(&cooling, Duration::from_secs(60), &mut restored_ports)
            .unwrap();
        assert!(
            restored.last_cooling_rtf() > 0.0,
            "the reused unit must carry delivered runtime before restore"
        );
        assert!(
            restored.telemetry().get(tk::RUNTIME_FRACTION) > Some(0.0),
            "the reused unit must publish delivered runtime before restore"
        );

        restored.load_state(&checkpoint).unwrap();

        assert_eq!(
            restored.telemetry().get(tk::CRANKCASE_KW),
            Some(0.0),
            "restore must not retain the replaced run's transient crankcase draw"
        );
        assert_eq!(
            restored.last_cooling_rtf(),
            0.0,
            "restore must not retain the replaced run's delivered compressor runtime"
        );
        assert_eq!(
            restored.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "restore must not publish the replaced run's delivered compressor runtime"
        );
    }

    #[test]
    fn state_round_trip_preserves_dr_state() {
        use hares_types::{ControlSignal, DRLevel};

        let cfg = ac_config();
        // Zone is above cooling setpoint so cooling is active.
        let e = env(27.0, 0.008, 19.0, 35.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Apply a Critical DR event with a 300 s duration.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: Some(300.0),
        })
        .unwrap();

        let saved = eq.save_state().unwrap();

        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &e).unwrap();
        restored.load_state(&saved).unwrap();

        assert_eq!(
            restored.core.dr_level,
            DRLevel::Critical,
            "dr_level must survive save/load"
        );
        assert!(
            restored.core.dr_setpoint_offset_c > 0.0,
            "dr_setpoint_offset_c must be non-zero after Critical DR (got {})",
            restored.core.dr_setpoint_offset_c
        );
        assert_eq!(
            restored.core.dr_duration_remaining_s,
            Some(300.0),
            "dr_duration_remaining_s must survive save/load"
        );
        assert!(
            restored.core.dr_load_fraction < 1.0,
            "dr_load_fraction must be < 1.0 after Critical DR (got {})",
            restored.core.dr_load_fraction
        );
    }
}

#[cfg(test)]
mod ideal_capacity_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, GridState, HumidityAccumulator, OperatingMode, PortSlots,
        ThermalAccumulator, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::AirConditioner;
    use super::tests::{
        independent_delivery_w, independent_economizer_terms, independent_ideal_stages,
        independent_unfanned_variable_root,
    };
    use crate::hvac::oa_damper::{EconomizerConfig, OaDamperConfig};
    use crate::{
        CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig, HvacSetpointConfig,
    };

    /// Build an `EnvironmentState` with a configurable zone temperature and time resolution.
    fn make_env(zone_temp_c: f64, time_res_s: i64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.010,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 35.0,
                outdoor_humidity_ratio: 0.012,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(time_res_s),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// AC with setpoint=24°C, hysteresis=1°C, single-speed, flat biquadratic curves.
    fn ac_config() -> EquipmentConfig {
        super::typed_ac_test_config(0.33)
    }

    fn make_ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        }
    }

    // At 60 s timestep (fine resolution), cooling runs the same solver-driven
    // ideal-capacity path as coarse resolution: a 4000 W net-sensible request
    // cycles the single stage below rated capacity with the PLF-derived RTF.
    #[test]
    fn fine_timestep_ideal_capacity_signal_produces_fractional_rtf() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        // 26°C exceeds FSM turn-on threshold of 25°C.
        let env = make_env(26.0, 60);
        eq.init(&cfg, &env).unwrap();
        let stage0 = independent_ideal_stages(&env, &eq.core)[0];
        let expected_plr = 4_000.0 / (stage0.shr * stage0.capacity_w - stage0.blower_fan_w);
        let expected_plf = (1.0 - 0.20 * (1.0 - expected_plr)).clamp(0.7, 1.0);
        let expected_rtf = expected_plr / expected_plf;
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -4_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        let mut ports = make_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(f64::NAN);
        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap_or(f64::NAN);
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(f64::NAN);
        let sensible_w = ports
            .thermal
            .iter()
            .find(|thermal| thermal.zone == ZoneId(1))
            .map(|thermal| thermal.sensible_gain_w)
            .unwrap_or(f64::NAN);
        assert!(
            (sensible_w - (-4_000.0)).abs() < 1e-6,
            "served-zone net sensible delivery must close on the -4000 W request, got {sensible_w}"
        );
        assert!(
            (plr - expected_plr).abs() < 1e-12,
            "the net-sensible request must set PLR {expected_plr}, got {plr}"
        );
        assert!(
            (plf - expected_plf).abs() < 1e-12,
            "the Stage 0 PLF curve at PLR {expected_plr} must be {expected_plf}, got {plf}"
        );
        assert!(
            (rtf - expected_rtf).abs() < 1e-12,
            "RTF must be PLR / PLF = {expected_rtf}, got {rtf}"
        );
        assert!(
            (eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(f64::NAN)
                - ports.electrical.load_power_w)
                .abs()
                < 1e-9,
            "electric telemetry must match the electrical port"
        );
    }

    // At 900 s timestep (coarse resolution), a solver-provided 4000 W
    // net-sensible request cycles the single stage below its rated sensible
    // capacity: the cycling PLR and its derived PLF set a fractional RTF.
    #[test]
    fn coarse_timestep_ideal_signal_produces_fractional_rtf() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        // 26°C exceeds FSM turn-on threshold of 25°C; FSM enters Cooling.
        let env = make_env(26.0, 900);
        eq.init(&cfg, &env).unwrap();
        let stage0 = independent_ideal_stages(&env, &eq.core)[0];
        let expected_plr = 4_000.0 / (stage0.shr * stage0.capacity_w - stage0.blower_fan_w);
        let expected_plf = (1.0 - 0.20 * (1.0 - expected_plr)).clamp(0.7, 1.0);
        let expected_rtf = expected_plr / expected_plf;
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -4_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        let mut ports = make_ports();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(f64::NAN);
        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap_or(f64::NAN);
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(f64::NAN);
        let sensible_w = ports
            .thermal
            .iter()
            .find(|thermal| thermal.zone == ZoneId(1))
            .map(|thermal| thermal.sensible_gain_w)
            .unwrap_or(f64::NAN);
        assert!(
            (sensible_w - (-4_000.0)).abs() < 1e-6,
            "served-zone net sensible delivery must close on the -4000 W request, got {sensible_w}"
        );
        assert!(
            (plr - expected_plr).abs() < 1e-12,
            "the net-sensible request must set PLR {expected_plr}, got {plr}"
        );
        assert!(
            (plf - expected_plf).abs() < 1e-12,
            "the Stage 0 PLF curve at PLR {expected_plr} must be {expected_plf}, got {plf}"
        );
        assert!(
            (rtf - expected_rtf).abs() < 1e-12,
            "RTF must be PLR / PLF = {expected_rtf}, got {rtf}"
        );
    }

    // At 900 s timestep with no solver signal and zone below the FSM cooling turn-on
    // threshold (25°C), the thermostat stays Deadband → AC is off.
    #[test]
    fn coarse_timestep_no_signal_below_fsm_threshold_produces_zero_rtf() {
        let cfg = ac_config();
        let mut eq = AirConditioner::new(cfg.clone());
        // 22°C is below FSM turn-on threshold (25°C); thermostat stays Deadband.
        let env = make_env(22.0, 900);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        assert_eq!(
            rtf, 0.0,
            "900 s timestep with zone below FSM turn-on and no solver signal must \
             produce RTF=0.0, got {rtf}"
        );
    }

    #[test]
    fn max_capacity_fraction_clips_cooling_output() {
        let cfg = ac_config();
        let environment = make_env(26.0, 900);

        // Baseline: run at full ideal capacity (rated = 8000 W).
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -8_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = make_ports();
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();
        let full_cooling_w = eq
            .telemetry()
            .get(tk::SENSIBLE_COOLING_W)
            .unwrap_or(0.0)
            .abs()
            + eq.telemetry()
                .get(tk::LATENT_COOLING_W)
                .unwrap_or(0.0)
                .abs();
        assert!(
            full_cooling_w > 1000.0,
            "baseline should produce meaningful output"
        );

        // Apply MaxCapacityFraction(0.5) -- output must not exceed ~50% of baseline.
        let mut eq2 = AirConditioner::new(cfg.clone());
        eq2.init(&cfg, &environment).unwrap();
        eq2.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
            .unwrap();
        eq2.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -8_000.0,
            degraded: false,
        })
        .unwrap();
        eq2.update_control(&environment);
        let mut ports2 = make_ports();
        eq2.step(&environment, Duration::from_secs(900), &mut ports2)
            .unwrap();
        let capped_cooling_w = eq2
            .telemetry()
            .get(tk::SENSIBLE_COOLING_W)
            .unwrap_or(0.0)
            .abs()
            + eq2
                .telemetry()
                .get(tk::LATENT_COOLING_W)
                .unwrap_or(0.0)
                .abs();
        let limit = full_cooling_w * 0.55;
        eprintln!(
            "DBG frac3real: capped={capped_cooling_w} full={full_cooling_w} frac={}",
            eq2.core.hvac.control.max_capacity_fraction
        );
        assert!(
            capped_cooling_w <= limit,
            "MaxCapacityFraction(0.5) should limit output to ~50%; \
             got {capped_cooling_w:.1}W vs full {full_cooling_w:.1}W (limit={limit:.1}W)"
        );
    }

    // Test: RoomAC ideal_target() delegation to CoolingCore.
    //
    // At a coarse timestep (>= 5 min), use_ideal_capacity() returns true for AcCooler
    // equipment types (which RoomAC uses). RoomAC delegates ideal_target() to
    // CoolingCore, same delegation pattern as AirConditioner.
    #[test]
    fn room_ac_ideal_target_returns_some_at_coarse_timestep() {
        use super::RoomAC;
        use crate::RoomAcConfig;

        // Build a RoomAC: zone_id=1, cooling_setpoint=24°C, hysteresis=1°C.
        let cfg = EquipmentConfig::from_typed(
            "rac".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 0.33,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_source: None,
                    heating_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W),
                shr: None,
                startup_cd: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();

        let mut eq = RoomAC::new(cfg.clone());
        // Zone above cooling turn-on threshold: 26°C > setpoint+hysteresis = 25°C.
        // Coarse timestep (900 s >= 300 s threshold) → use_ideal = true.
        let env = make_env(26.0, 900);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        // After update_control with a hot zone and coarse timestep, ideal_target() must
        // return Some((ZoneId(1), ~24.0)) — the zone id and cooling setpoint.
        let target = eq.ideal_target();
        assert!(
            target.is_some(),
            "RoomAC ideal_target() must return Some at coarse timestep (900 s) when zone \
             (26°C) is above cooling turn-on threshold; got None"
        );
        let (zone_id, setpoint_c) = target.unwrap();
        assert_eq!(
            zone_id,
            ZoneId(1),
            "RoomAC ideal_target zone must match configured zone_id"
        );
        assert!(
            (setpoint_c - 24.0).abs() < 0.5,
            "RoomAC ideal_target setpoint must reflect cooling setpoint (~24°C); got {setpoint_c:.2}°C"
        );
    }

    // Companion: at a fine timestep (60 s), Room AC routes to ideal capacity
    // and exposes the same ideal target as AirConditioner (parity check).
    #[test]
    fn room_ac_ideal_target_returns_some_at_fine_timestep() {
        use super::RoomAC;
        use crate::RoomAcConfig;

        let cfg = EquipmentConfig::from_typed(
            "rac_fine".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 0.33,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_source: None,
                    heating_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W),
                shr: None,
                startup_cd: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();

        let mut eq = RoomAC::new(cfg.clone());
        // Fine timestep (60 s) shares the unified ideal routing.
        let env = make_env(26.0, 60);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let target = eq.ideal_target();
        assert!(
            target.is_some(),
            "RoomAC ideal_target() must return Some at fine timestep (60 s) \
             when the thermostat calls for cooling"
        );
        let (zone_id, setpoint_c) = target.unwrap();
        assert_eq!(zone_id, ZoneId(1));
        assert!((setpoint_c - 24.0).abs() < 0.5);
    }

    // Verify RoomAC and AirConditioner return identical ideal_target() outputs
    // for identical input conditions — the same delegation to CoolingCore.
    #[test]
    fn room_ac_ideal_target_matches_air_conditioner_parity() {
        use crate::{CentralAirConditionerConfig, DuctConfig, RoomAcConfig};

        let ac_cfg = EquipmentConfig::from_typed(
            "ac_par".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 0.33,
                shr: None,
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_source: None,
                    heating_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: None,
                fraction_load_served: Some(1.0),
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();

        let rac_cfg = EquipmentConfig::from_typed(
            "rac_par".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 0.33,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_source: None,
                    heating_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W),
                shr: None,
                startup_cd: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();

        let env = make_env(26.0, 900);

        let mut ac = AirConditioner::new(ac_cfg.clone());
        ac.init(&ac_cfg, &env).unwrap();
        ac.update_control(&env);

        let mut rac = super::RoomAC::new(rac_cfg.clone());
        rac.init(&rac_cfg, &env).unwrap();
        rac.update_control(&env);

        let ac_target = ac.ideal_target();
        let rac_target = rac.ideal_target();

        // Both must return Some with the same zone and setpoint.
        assert!(
            ac_target.is_some(),
            "AirConditioner must return Some ideal_target at coarse timestep"
        );
        assert!(
            rac_target.is_some(),
            "RoomAC must return Some ideal_target at coarse timestep"
        );
        let (ac_zone, ac_sp) = ac_target.unwrap();
        let (rac_zone, rac_sp) = rac_target.unwrap();
        assert_eq!(ac_zone, rac_zone, "zone IDs must match");
        assert!(
            (ac_sp - rac_sp).abs() < 0.01,
            "AirConditioner setpoint ({ac_sp:.3}°C) and RoomAC setpoint ({rac_sp:.3}°C) must match"
        );
    }

    // ── Ducted ideal cooling ────────────────────────────────────────────────

    /// Heat-pump startup previews inside the ideal inversion copy the timer;
    /// the runtime timer advances exactly once in the committing step, so the
    /// inversion multiplier and the delivered ramp agree on a single advance.
    #[test]
    fn ideal_cooling_startup_preview_advances_the_runtime_timer_once() {
        let cfg = super::typed_ac_test_config(0.33)
            .typed::<CentralAirConditionerConfig>()
            .unwrap();
        let cfg = {
            let mut typed = cfg;
            typed.startup_cd = Some(0.25);
            typed.hysteresis_c = Some(1.0);
            EquipmentConfig::from_typed(
                "AC startup".to_string(),
                "Air Conditioner".to_string(),
                typed,
            )
            .unwrap()
        };
        let env = make_env(26.0, 900);
        let mut core = super::CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &env).unwrap();
        core.hvac.config.equipment_type = super::HvacEquipmentType::MiniSplitCool;
        core.hvac.runtime.startup.c_d = 0.25;
        core.hvac.runtime.startup.time_since_start_min = 0.0;
        core.hvac.runtime.startup.was_on = false;
        core.hvac.runtime.startup.reset_count = 0;
        core.operating_mode = OperatingMode::Cooling;
        core.use_ideal = true;
        core.ideal_capacity_w = -500.0;
        core.ideal_capacity_signal_arrived = true;
        core.hvac.runtime.duty_cycle = 1.0;

        // Pure resolution and the delivery predicate must not advance the
        // runtime timer even though they preview the startup multiplier.
        let _ = core.resolve_coil_capacity_point(&env, 1.0).unwrap();
        assert!(core.coil_delivers_cooling(&env));
        assert_eq!(core.hvac.runtime.startup.time_since_start_min, 0.0);
        assert_eq!(core.hvac.runtime.startup.reset_count, 0);
        assert!(!core.hvac.runtime.startup.was_on);

        let perf = core.calculate_performance(&env, 1.0).unwrap();
        assert_eq!(
            core.hvac.runtime.startup.reset_count, 1,
            "the committing step must advance the startup edge exactly once"
        );
        assert!(
            (core.hvac.runtime.startup.time_since_start_min - 0.5).abs() < 1e-12,
            "the first 1-minute step must land the half-step startup timer, got {}",
            core.hvac.runtime.startup.time_since_start_min
        );
        assert!(core.hvac.runtime.startup.was_on);
        let net_sensible_w = perf.sensible_cooling_w - perf.fan_w;
        assert!(
            (net_sensible_w - 500.0).abs() < 1e-6,
            "the previewed startup multiplier must invert to the requested net sensible 500 W, got {net_sensible_w}"
        );
    }

    /// A ducted central AC with a distinct duct zone (2) so the served zone
    /// receives `dse` of the gross coil output. The capacity and EIR curves
    /// are flat, so the delivered coil capacity is the rated stage times its
    /// part-load ratio exactly.
    fn ducted_ideal_ac_config(dse: f64) -> EquipmentConfig {
        ducted_ideal_ac_config_with(dse, |_| {})
    }

    fn ducted_ideal_ac_config_with(
        dse: f64,
        mutator: impl FnOnce(&mut CentralAirConditionerConfig),
    ) -> EquipmentConfig {
        let mut typed = super::typed_ac_test_config(0.33)
            .typed::<CentralAirConditionerConfig>()
            .unwrap();
        typed.duct = DuctConfig {
            dse_cool: Some(dse),
            duct_zone_id: Some(2),
            ..DuctConfig::default()
        };
        // Flat single-speed curves: the delivered coil capacity is the rated
        // stage times its part-load ratio exactly, so the assertions are
        // deterministic. The variable-speed fixture overrides these.
        typed.capacity_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        mutator(&mut typed);
        EquipmentConfig::from_typed(
            "AC ducted ideal".to_string(),
            "Air Conditioner".to_string(),
            typed,
        )
        .unwrap()
    }

    /// A ducted variable-speed central AC with a flat `[2, 4, 6, 8] kW` ladder,
    /// so a pre-DSE request brackets deterministically between two stages.
    fn ducted_variable_speed_ideal_ac_config(dse: f64) -> EquipmentConfig {
        ducted_variable_speed_ideal_ac_config_with(dse, |_| {})
    }

    fn ducted_variable_speed_ideal_ac_config_with(
        dse: f64,
        mutator: impl FnOnce(&mut CentralAirConditionerConfig),
    ) -> EquipmentConfig {
        ducted_ideal_ac_config_with(dse, |typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.25; 4]);
            typed.stage_shrs = Some(vec![0.75; 4]);
            typed.fan_power_w = Some(0.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.capacity_biquadratic_coeffs =
                Some("[[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
            typed.eir_biquadratic_coeffs =
                Some("[[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
            mutator(typed);
        })
    }

    /// The coil's delivered capacity before the served-zone routing, the
    /// pre-DSE demand the inversion sizes the unit against.
    fn coil_cooling_w(eq: &AirConditioner) -> f64 {
        eq.telemetry()
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .unwrap_or(0.0)
            + eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap_or(0.0)
    }

    /// The served-zone coil cooling after DSE routing, before fan-heat and
    /// economizer netting.
    fn served_cooling_w(eq: &AirConditioner) -> f64 {
        eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0)
            + eq.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0)
    }

    fn served_zone_sensible_w(ports: &PortSlots, zone: ZoneId) -> f64 {
        ports
            .thermal
            .iter()
            .find(|thermal| thermal.zone == zone)
            .map(|thermal| thermal.sensible_gain_w)
            .unwrap_or(0.0)
    }

    fn served_zone_latent_w(ports: &PortSlots, zone: ZoneId) -> f64 {
        ports
            .thermal
            .iter()
            .find(|thermal| thermal.zone == zone)
            .map(|thermal| thermal.latent_gain_w)
            .unwrap_or(0.0)
    }

    /// A ducted single-speed ideal request is inverted from post-DSE net
    /// sensible demand, so the coil covers its SHR split and fan heat while
    /// the served zone receives the requested net sensible delivery.
    #[test]
    fn ducted_single_speed_ideal_cooling_delivers_the_post_dse_request() {
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 4_000.0;
        let cfg = ducted_ideal_ac_config(DSE);
        let env = make_env(26.0, 900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let gross_w = REQUEST_W / DSE;
        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(0.0);
        assert!(
            plr > 0.0 && plr < 1.0,
            "the 4000 W net request must cycle fractionally below the top stage, got PLR {plr}"
        );
        assert!(
            coil_cooling_w(&eq) > gross_w,
            "sub-unity SHR and fan heat need more than the {gross_w:.1} W pre-DSE \
             net sensible coil capacity, got {:.1} W",
            coil_cooling_w(&eq)
        );
        assert!(
            (served_cooling_w(&eq) - coil_cooling_w(&eq) * DSE).abs() < 1e-6,
            "the post-DSE coil cooling must be the DSE share of the pre-DSE coil delivery"
        );
        // The served-zone port carries the DSE-scaled net sensible delivery:
        // coil sensible minus fan heat (no economizer on this unit).
        let fan_heat_w = eq.telemetry().get(tk::FAN_HEAT_W).unwrap_or(0.0);
        let zone_sensible_w = served_zone_sensible_w(&ports, ZoneId(1));
        assert!(
            (zone_sensible_w - (-REQUEST_W)).abs() < 1e-6,
            "the served zone must receive -{REQUEST_W:.1} W net sensible, got {zone_sensible_w:.1} W"
        );
        let coil_sensible_pre_w = eq
            .telemetry()
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .unwrap_or(0.0);
        assert!(
            (zone_sensible_w - (-coil_sensible_pre_w + fan_heat_w) * DSE).abs() < 1e-6,
            "the zone sensible port must net coil sensible and fan heat before DSE routing"
        );
    }

    /// A ducted variable-speed request selects its bracket against the pre-DSE
    /// net sensible demand and delivers that demand to the served zone.
    #[test]
    fn ducted_variable_speed_ideal_cooling_brackets_and_delivers_the_pre_dse_request() {
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 3_000.0;
        let cfg = ducted_variable_speed_ideal_ac_config(DSE);
        let env = make_env(26.0, 900);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let gross_w = REQUEST_W / DSE;
        let stages = independent_ideal_stages(&env, &eq.core);
        let expected_root = (0..stages.len() - 1)
            .find_map(|low| {
                independent_unfanned_variable_root(stages[low], stages[low + 1], gross_w)
                    .map(|frac| (low, frac))
            })
            .expect("the pre-DSE request must root inside one stage bracket");
        let (expected_index, expected_frac) = expected_root;
        let zone_sensible_w = served_zone_sensible_w(&ports, ZoneId(1));
        assert!(
            (zone_sensible_w - (-REQUEST_W)).abs() < 1e-6,
            "the served zone must receive -{REQUEST_W:.1} W net sensible, got {zone_sensible_w:.1} W"
        );
        let index = eq.telemetry().get(tk::SPEED_INDEX).unwrap_or(-1.0);
        let frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap_or(-1.0);
        assert_eq!(
            index as usize, expected_index,
            "the request must select the exact stage bracket; got index {index}, fraction {frac}"
        );
        assert!(
            (frac - expected_frac).abs() < 1e-9,
            "the request must select the exact bracket fraction {expected_frac}, got {frac}"
        );
        assert!(
            coil_cooling_w(&eq) > gross_w,
            "sub-unity SHR must need more than the {gross_w:.1} W pre-DSE net sensible \
             coil capacity, got {:.1} W",
            coil_cooling_w(&eq)
        );
        assert!(
            (served_cooling_w(&eq) - coil_cooling_w(&eq) * DSE).abs() < 1e-6,
            "the post-DSE coil cooling must be the DSE share of the pre-DSE coil delivery"
        );
    }

    /// Variable-speed ideal delivery closes through the committing equipment
    /// step when the capacity cap, DX economizer branch, blended stage fan,
    /// and outdoor-air fan are all active.
    #[test]
    fn variable_speed_ideal_capped_economizer_delivery_closes_through_equipment_step() {
        let cap_fraction = 0.60;
        let bracket_weight = 0.5;
        let cfg = ducted_variable_speed_ideal_ac_config_with(1.0, |typed| {
            typed.duct = DuctConfig::default();
            typed.stage_shrs = Some(vec![0.80, 0.75, 0.70, 0.75]);
            typed.fan_power_w = Some(150.0);
            typed.economizer = Some(EconomizerConfig {
                changeover_setpoint_c: 10.0,
                damper: OaDamperConfig {
                    minimum_oa_flow_m3_s: 0.01,
                    design_oa_flow_m3_s: 0.10,
                    max_oa_dew_point_c: None,
                    min_oa_temp_c: None,
                },
            });
        });
        let mut env = make_env(26.0, 900);
        env.weather.outdoor_temp_c = 9.0;
        let mut terms = AirConditioner::new(cfg.clone());
        terms.init(&cfg, &env).unwrap();
        terms.core.damper_position_fraction = 1.0;
        let stages = independent_ideal_stages(&env, &terms.core);
        let max_stage_capacity_w = stages
            .iter()
            .map(|stage| stage.capacity_w)
            .fold(0.0_f64, f64::max);
        let low = stages[1];
        let high = stages[2];
        let blended_capacity_w =
            (1.0 - bracket_weight) * low.capacity_w + bracket_weight * high.capacity_w;
        let blended_shr = (1.0 - bracket_weight) * low.shr + bracket_weight * high.shr;
        let capped_capacity_w = blended_capacity_w.min(max_stage_capacity_w * cap_fraction);
        let (economizer_credit_w, oa_fan_w) = independent_economizer_terms(&env, &terms.core, 1.0);
        let fan_w = (1.0 - bracket_weight) * low.blower_fan_w
            + bracket_weight * high.blower_fan_w
            + oa_fan_w;
        let request_w =
            independent_delivery_w(capped_capacity_w, blended_shr, economizer_credit_w, fan_w);
        assert!(capped_capacity_w > economizer_credit_w);
        assert!(request_w > 0.0);

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_sequential_allocation_mode(true);
        eq.apply_control(&ControlSignal::MaxCapacityFraction {
            fraction: cap_fraction,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -request_w,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        assert_eq!(eq.core.damper_position_fraction, 1.0);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let delivered_w = served_zone_sensible_w(&ports, ZoneId(1));
        assert!(
            (delivered_w + request_w).abs() < 1e-6,
            "capped variable-speed economizer delivery must close on {request_w} W, got {delivered_w} W"
        );
        assert!(eq.telemetry().get(tk::ECONOMIZER_FREE_COOLING_W).unwrap() > 0.0);
        assert!(eq.telemetry().get(tk::FAN_HEAT_W).unwrap() > 0.0);
    }

    /// A unity-DSE unit is unchanged by the inversion: every published surface
    /// matches an otherwise identical unit with no duct declaration, bit for bit.
    #[test]
    fn unity_dse_ideal_cooling_matches_the_post_dse_request_bit_for_bit() {
        const REQUEST_W: f64 = 4_000.0;
        let env = make_env(26.0, 900);
        let run = |cfg: EquipmentConfig| {
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -REQUEST_W,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&env);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            (eq, ports)
        };
        let unity_cfg = ducted_ideal_ac_config(1.0);
        let unducted_cfg = ducted_ideal_ac_config_with(1.0, |typed| {
            typed.duct = DuctConfig::default();
        });
        let (unity, unity_ports) = run(unity_cfg.clone());
        let (unducted, unducted_ports) = run(unducted_cfg.clone());

        assert!(
            (served_zone_sensible_w(&unity_ports, ZoneId(1)) + REQUEST_W).abs() < 1e-6,
            "a unity-DSE unit must deliver -{REQUEST_W:.1} W net sensible, got {}",
            served_zone_sensible_w(&unity_ports, ZoneId(1))
        );
        assert!(
            (served_zone_sensible_w(&unducted_ports, ZoneId(1)) + REQUEST_W).abs() < 1e-6,
            "the unducted default-DSE unit must deliver the same net sensible request"
        );
        assert_eq!(unity.telemetry(), unducted.telemetry());
        assert_eq!(unity.core_output(), unducted.core_output());
        assert_eq!(unity_ports, unducted_ports);
        // Unmodified duct state is restored from each unit's own configured
        // init rather than duplicated in the blob, and restoring each blob
        // must reproduce identical published state.
        let restore = |cfg: &EquipmentConfig, blob: &[u8]| {
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(cfg, &env).unwrap();
            eq.load_state(blob).unwrap();
            (eq.telemetry().clone(), eq.core_output().clone())
        };
        let unity_state = unity.save_state().unwrap();
        let unducted_state = unducted.save_state().unwrap();
        assert_eq!(
            restore(&unity_cfg, &unity_state),
            restore(&unducted_cfg, &unducted_state)
        );
    }

    /// When the inverted request exceeds the coil's nameplate, both speed
    /// paths saturate at the pre-DSE rating rather than at the raw request.
    #[test]
    fn ducted_ideal_cooling_saturates_at_the_pre_dse_nameplate() {
        type ConfigFor = fn(f64) -> EquipmentConfig;
        let configs: [(&str, ConfigFor); 2] = [
            ("single speed", ducted_ideal_ac_config),
            ("variable speed", ducted_variable_speed_ideal_ac_config),
        ];
        for (speed_label, config_for) in configs {
            let cfg = config_for(0.5);
            let env = make_env(26.0, 900);
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -7_000.0,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&env);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

            assert_eq!(
                coil_cooling_w(&eq),
                8_000.0,
                "{speed_label}: the coil must saturate at its 8000 W nameplate"
            );
            assert_eq!(
                served_cooling_w(&eq),
                4_000.0,
                "{speed_label}: the served zone must receive nameplate * DSE"
            );
            assert_eq!(
                eq.telemetry().get(tk::PART_LOAD_RATIO),
                Some(1.0),
                "{speed_label}: saturation must hold full duty"
            );
        }
    }

    /// Zero, wrong-sign, and sub-epsilon negative requests hold every cooling
    /// component off for both single-speed and variable-speed units. The
    /// sub-epsilon case uses a small DSE so an unguarded division would
    /// inflate the noise past `f64::EPSILON`.
    #[test]
    fn ducted_ideal_cooling_holds_off_zero_wrong_sign_and_sub_epsilon_requests() {
        type ConfigFor = fn(f64) -> EquipmentConfig;
        let configs: [(&str, ConfigFor); 2] = [
            ("single speed", ducted_ideal_ac_config),
            ("variable speed", ducted_variable_speed_ideal_ac_config),
        ];
        for (speed_label, config_for) in configs {
            for (label, request_w, dse) in [
                ("zero", 0.0, 0.8),
                ("wrong sign", 1_000.0, 0.8),
                (
                    "sub-epsilon negative noise at small DSE",
                    -f64::EPSILON / 2.0,
                    1e-8,
                ),
            ] {
                let cfg = config_for(dse);
                let env = make_env(26.0, 900);
                let mut eq = AirConditioner::new(cfg.clone());
                eq.init(&cfg, &env).unwrap();
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: request_w,
                    degraded: false,
                })
                .unwrap();
                eq.update_control(&env);
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

                for key in [
                    tk::COIL_SENSIBLE_COOLING_W,
                    tk::COIL_LATENT_COOLING_W,
                    tk::SENSIBLE_COOLING_W,
                    tk::LATENT_COOLING_W,
                    tk::COMPRESSOR_KW,
                    tk::FAN_KW,
                ] {
                    let value = eq.telemetry().get(key).unwrap_or(f64::NAN);
                    assert!(
                        value.abs() < 1e-9,
                        "{speed_label} {label}: {key} must hold off, got {value}"
                    );
                }
                assert_eq!(
                    served_zone_sensible_w(&ports, ZoneId(1)),
                    0.0,
                    "{speed_label} {label}: the served zone must receive no sensible cooling"
                );
                assert_eq!(
                    served_zone_latent_w(&ports, ZoneId(1)),
                    0.0,
                    "{speed_label} {label}: the served zone must receive no latent cooling"
                );
            }
        }
    }

    /// A post-dispatch reconciliation holds a zero-DSE unit off and rests its
    /// economizer damper, even after a control pass opened it.
    #[test]
    fn ducted_refresh_ideal_capacity_staging_holds_off_at_zero_dse() {
        let cfg = ducted_ideal_ac_config_with(0.0, |typed| {
            typed.economizer = Some(changeover_only_economizer_config());
        });
        // Cold outdoor air below the changeover would open the damper on a
        // served call; the zero-DSE refresh must rest it again.
        let mut env = make_env(26.0, 900);
        env.weather.outdoor_temp_c = 9.0;
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -5_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        assert_eq!(
            eq.core.damper_position_fraction, 1.0,
            "the cooling call below the changeover opens the damper"
        );
        assert_eq!(
            eq.core.hvac.runtime.duty_cycle, 1.0,
            "the single-speed ideal control pass commits full duty"
        );

        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.core.operating_mode,
            OperatingMode::Off,
            "a zero-DSE unit must stay off through refresh"
        );
        assert_eq!(eq.core.hvac.runtime.duty_cycle, 0.0);
        assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
        assert_eq!(
            eq.core.damper_position_fraction,
            eq.core
                .economizer
                .as_ref()
                .unwrap()
                .minimum_position_fraction,
            "refresh must rest the economizer damper at its minimum position"
        );
    }

    /// A zero effective DSE fails every cooling output closed, including with
    /// an economizer whose damper the cooling call would otherwise open.
    #[test]
    fn ducted_zero_dse_ideal_cooling_fails_closed_with_economizer() {
        for (speed_label, cfg) in [
            (
                "single speed",
                ducted_ideal_ac_config_with(0.0, |typed| {
                    typed.economizer = Some(changeover_only_economizer_config());
                }),
            ),
            (
                "variable speed",
                ducted_variable_speed_ideal_ac_config_with(0.0, |typed| {
                    typed.economizer = Some(changeover_only_economizer_config());
                }),
            ),
        ] {
            // Cold outdoor air below the changeover would open the damper and
            // deliver free cooling if the zero-DSE unit did not hold off.
            let mut env = make_env(26.0, 900);
            env.weather.outdoor_temp_c = 9.0;
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -5_000.0,
                degraded: false,
            })
            .unwrap();
            assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
            assert_eq!(
                eq.core.damper_position_fraction, 1.0,
                "{speed_label}: the cooling call below the changeover arms the economizer"
            );
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

            for key in [
                tk::COIL_SENSIBLE_COOLING_W,
                tk::COIL_LATENT_COOLING_W,
                tk::SENSIBLE_COOLING_W,
                tk::LATENT_COOLING_W,
                tk::COMPRESSOR_KW,
                tk::FAN_KW,
                tk::ECONOMIZER_FREE_COOLING_W,
            ] {
                assert_eq!(
                    eq.telemetry().get(key).unwrap_or(f64::NAN),
                    0.0,
                    "{speed_label}: a zero-DSE unit must hold {key} at zero"
                );
            }
            assert_eq!(served_zone_sensible_w(&ports, ZoneId(1)), 0.0);
            assert_eq!(served_zone_latent_w(&ports, ZoneId(1)), 0.0);
        }
    }

    /// The economizer fixture for the ducted ideal tests: the minimum position
    /// passes 0.05 m3/s, the design flow is 0.5 m3/s, and no lockout holds the
    /// damper shut, so the dry-bulb changeover alone decides the position.
    fn changeover_only_economizer_config() -> EconomizerConfig {
        EconomizerConfig {
            changeover_setpoint_c: 10.0,
            damper: OaDamperConfig {
                minimum_oa_flow_m3_s: 0.05,
                design_oa_flow_m3_s: 0.5,
                max_oa_dew_point_c: None,
                min_oa_temp_c: None,
            },
        }
    }

    /// On the starved ideal fallback path (ideal mode enabled with no arrived
    /// `IdealCapacity` signal), a fractional multi-stage bracket must evaluate
    /// its coil through the common blended entering-air contract
    /// (`steady_full_on_stage_coils`), matching an otherwise identical
    /// non-ideal unit at the same bracket and duty.
    #[test]
    fn starved_ideal_fractional_multi_stage_matches_non_ideal_steady_coil_contract() {
        let cfg = ducted_ideal_ac_config_with(1.0, |cfg| {
            cfg.duct = DuctConfig::default();
            cfg.speed_control_mode = Some(crate::hvac::SpeedControlMode::MultiSpeedInterpolated);
            cfg.number_of_speeds = 2;
            cfg.capacity_w = 8_000.0;
            cfg.stage_capacities_w = Some(vec![4_000.0, 8_000.0]);
            cfg.stage_eirs = Some(vec![0.30, 0.35]);
            cfg.stage_shrs = Some(vec![0.80, 0.65]);
            cfg.fan_power_w = Some(600.0);
            cfg.startup_cd = Some(0.0);
        });

        let mut env = make_env(26.0, 900);
        env.zones[0].humidity_ratio = 0.012;

        let run_bracket = |use_ideal: bool| {
            let mut core = super::CoolingCore::new(cfg.clone(), false);
            core.init(&cfg, &env).unwrap();
            core.use_ideal = use_ideal;
            core.operating_mode = OperatingMode::Cooling;
            core.hvac.runtime.last_speed_index = 0;
            core.hvac.runtime.last_speed_frac = 0.5;
            core.hvac.runtime.duty_cycle = 1.0;
            // Starved fallback: no IdealCapacity signal arrived.
            assert!(!core.ideal_capacity_signal_arrived);
            assert_eq!(core.ideal_capacity_w, 0.0);
            core.calculate_performance(&env, 15.0).unwrap()
        };

        let non_ideal = run_bracket(false);
        let starved_ideal = run_bracket(true);

        assert_eq!(
            starved_ideal.shr.to_bits(),
            non_ideal.shr.to_bits(),
            "starved ideal fallback must match non-ideal SHR: starved={}, non_ideal={}",
            starved_ideal.shr,
            non_ideal.shr
        );
        assert_eq!(
            starved_ideal.supply_temp_c.to_bits(),
            non_ideal.supply_temp_c.to_bits(),
            "starved ideal fallback must match non-ideal supply temp: starved={}, non_ideal={}",
            starved_ideal.supply_temp_c,
            non_ideal.supply_temp_c
        );
        assert_eq!(
            starved_ideal.sensible_cooling_w.to_bits(),
            non_ideal.sensible_cooling_w.to_bits(),
            "starved ideal fallback must match non-ideal sensible cooling: starved={}, non_ideal={}",
            starved_ideal.sensible_cooling_w,
            non_ideal.sensible_cooling_w
        );
        assert_eq!(
            starved_ideal.latent_cooling_w.to_bits(),
            non_ideal.latent_cooling_w.to_bits(),
            "starved ideal fallback must match non-ideal latent cooling: starved={}, non_ideal={}",
            starved_ideal.latent_cooling_w,
            non_ideal.latent_cooling_w
        );
    }

    /// A cooling call that opens the economizer on this step must be evaluated
    /// against that new damper position, not the previous step's closed position.
    /// A fan-overcome coil has no net sensible delivery without free cooling,
    /// while the opening supplies a positive sensible residual.
    #[test]
    fn prepared_preview_uses_current_economizer_opening() {
        let config_for = |with_economizer: bool| {
            ducted_ideal_ac_config_with(1.0, |typed| {
                typed.duct = DuctConfig::default();
                typed.capacity_biquadratic_coeffs = Some("[[1.0,0,0,0,0,0]]".to_string());
                typed.fan_power_w = Some(3_760.0);
                if with_economizer {
                    let mut economizer = changeover_only_economizer_config();
                    economizer.damper.minimum_oa_flow_m3_s = 0.01;
                    economizer.damper.design_oa_flow_m3_s = 0.1;
                    typed.economizer = Some(economizer);
                }
            })
        };
        let mut env = make_env(30.0, 900);
        env.weather.outdoor_temp_c = 9.0;
        env.zones[0].humidity_ratio = 0.020;

        let no_economizer_cfg = config_for(false);
        let mut without_economizer = AirConditioner::new(no_economizer_cfg.clone());
        without_economizer.init(&no_economizer_cfg, &env).unwrap();
        without_economizer.core.coil_ao_by_stage = vec![0.15];
        without_economizer.prepare_control(&env);
        let no_economizer_shr = independent_ideal_stages(&env, &without_economizer.core)[0].shr;
        assert!(
            !without_economizer.preview_hvac_call(&env),
            "fixture: a fan-overcome coil without free cooling must have no sensible delivery, got SHR {no_economizer_shr}"
        );

        let cfg = config_for(true);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.core.coil_ao_by_stage = vec![0.15];
        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -20.0,
            degraded: false,
        })
        .unwrap();
        let has_delivery = eq.ideal_capacity_has_delivery(&env, 24.0, -20.0);
        assert!(
            preview,
            "the prepared preview must include the economizer opening on this step"
        );
        assert!(
            has_delivery,
            "the solved request must include the economizer opening on this step"
        );

        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            served_zone_sensible_w(&ports, ZoneId(1)) < -1.0,
            "the committing step must deliver free cooling, got {} W",
            served_zone_sensible_w(&ports, ZoneId(1))
        );
    }

    /// On a heat-pump cooler cold start whose startup-degraded sensible
    /// capacity is overcome by blower fan heat (while full-startup capacity
    /// clears fan heat), the pre-dispatch `ideal_capacity_has_delivery`
    /// predicate must agree with the committing step's zero delivery rather
    /// than previewing full startup (`on_now = false` -> multiplier 1.0).
    #[test]
    fn cold_start_fan_overcome_ideal_delivery_predicate_matches_committed_delivery() {
        let cfg = ducted_ideal_ac_config_with(1.0, |typed| {
            typed.duct = DuctConfig::default();
            typed.capacity_w = 4_000.0;
            typed.eir = 0.33;
            typed.shr = Some(0.75);
            typed.fan_power_w = Some(350.0);
            typed.startup_cd = Some(0.25);
            typed.hysteresis_c = Some(1.0);
            typed.capacity_biquadratic_coeffs = Some("[[1.0,0,0,-0.02,0,0]]".to_string());
            typed.eir_biquadratic_coeffs = Some("[[1.0,0,0,0,0,0]]".to_string());
        });

        // 300 s coarse step automatically enables ideal mode. With startup_cd = 0.25
        // (t_full = 5.4 min), cold-start t = 2.5 min yields multiplier ~0.848.
        // At 45.25 C outdoor air the capacity curve degrades to 0.095 * 4000 = 380 W:
        // full-startup sensible (~380 W) clears 350 W fan heat, while cold-start
        // sensible (~322 W) is overcome by fan heat.
        let mut env = make_env(26.0, 300);
        env.weather.outdoor_temp_c = 45.25;
        env.zones[0].humidity_ratio = 0.002;

        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.core.hvac.config.equipment_type = super::HvacEquipmentType::AshpHeatPumpCooling;
        eq.core.hvac.runtime.startup.c_d = 0.25;
        eq.core.hvac.runtime.startup.time_since_start_min = 0.0;
        eq.core.hvac.runtime.startup.was_on = false;

        // Mirror the real pre-dispatch sequence in `SolverFeedback::any_indoor_hvac_will_deliver`:
        // control commits with no IdealCapacity signal yet, then the delivery
        // predicate evaluates the solved request before dispatch.
        eq.prepare_control(&env);
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let solved_capacity_w = -20.0;
        let predicted_delivery = eq.ideal_capacity_has_delivery(&env, 24.0, solved_capacity_w);

        // Dispatch the solved request and commit the step.
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: solved_capacity_w,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();

        let committed_sensible_w = served_zone_sensible_w(&ports, ZoneId(1));
        let committed_delivers = committed_sensible_w < -1.0;
        assert!(
            !committed_delivers,
            "precondition: cold-start fan heat must overcome startup-degraded sensible cooling, \
             got committed sensible {committed_sensible_w:.3} W"
        );
        assert_eq!(
            predicted_delivery, committed_delivers,
            "pre-dispatch ideal_capacity_has_delivery must match committed cold-start delivery \
             (predicted={predicted_delivery}, committed_sensible_w={committed_sensible_w:.3})"
        );
        assert_eq!(eq.core.run_time_s, 0.0);
        assert_eq!(eq.core.cycle_on_steps, 0);
        assert_eq!(eq.core.hvac.runtime.time_at_current_speed_s, 0.0);
        assert_eq!(eq.core.hvac.runtime.startup.time_since_start_min, 0.0);
        assert!(!eq.core.hvac.runtime.startup.was_on);
    }

    #[test]
    fn ideal_stage_cache_matches_uncached_commit_and_invalidates_on_condition_change_or_restore() {
        let cfg = ducted_ideal_ac_config_with(1.0, |typed| {
            typed.duct = DuctConfig::default();
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![3_000.0, 5_000.0, 7_500.0, 10_000.0]);
            typed.stage_eirs = Some(vec![0.24, 0.26, 0.28, 0.31]);
            typed.stage_shrs = Some(vec![0.82, 0.78, 0.75, 0.72]);
            typed.fan_power_w = Some(300.0);
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(1.0);
        });

        let base_env = make_env(26.5, 900);
        let mut cached = AirConditioner::new(cfg.clone());
        cached.init(&cfg, &base_env).unwrap();
        let mut fresh = AirConditioner::new(cfg.clone());
        fresh.init(&cfg, &base_env).unwrap();

        // Warm the condition-keyed stage cache through both preview predicates
        // before committing the step on `cached`, while `fresh` skips previews.
        cached.prepare_control(&base_env);
        assert!(cached.preview_hvac_call(&base_env));
        assert_eq!(cached.update_control(&base_env), OperatingMode::Cooling);
        assert!(cached.ideal_capacity_has_delivery(&base_env, 24.0, -4_500.0));

        fresh.prepare_control(&base_env);
        assert_eq!(fresh.update_control(&base_env), OperatingMode::Cooling);

        let signal = ControlSignal::IdealCapacity {
            capacity_w: -4_500.0,
            degraded: false,
        };
        cached.apply_control(&signal).unwrap();
        fresh.apply_control(&signal).unwrap();
        cached.refresh_ideal_capacity_staging(&base_env);
        fresh.refresh_ideal_capacity_staging(&base_env);

        let mut cached_ports = PortSlots::from_declarations(cached.ports());
        let mut fresh_ports = PortSlots::from_declarations(fresh.ports());
        cached
            .step(&base_env, Duration::from_secs(900), &mut cached_ports)
            .unwrap();
        fresh
            .step(&base_env, Duration::from_secs(900), &mut fresh_ports)
            .unwrap();
        assert_eq!(
            served_zone_sensible_w(&cached_ports, ZoneId(1)).to_bits(),
            served_zone_sensible_w(&fresh_ports, ZoneId(1)).to_bits(),
            "preview-cached commit must match an uncached commit bit-for-bit"
        );
        assert_eq!(
            cached_ports.electrical.net_active_w().to_bits(),
            fresh_ports.electrical.net_active_w().to_bits(),
            "preview-cached electrical draw must match an uncached commit bit-for-bit"
        );

        // Changing any psychrometric or outdoor condition must miss the cache
        // and match a fresh unit bit-for-bit.
        let mut shifted_env = base_env.clone();
        shifted_env.zones[0].humidity_ratio = 0.015;
        shifted_env.weather.outdoor_temp_c = 40.0;
        cached.prepare_control(&shifted_env);
        assert!(cached.preview_hvac_call(&shifted_env));
        assert_eq!(cached.update_control(&shifted_env), OperatingMode::Cooling);
        fresh.prepare_control(&shifted_env);
        assert_eq!(fresh.update_control(&shifted_env), OperatingMode::Cooling);
        cached.apply_control(&signal).unwrap();
        fresh.apply_control(&signal).unwrap();
        cached.refresh_ideal_capacity_staging(&shifted_env);
        fresh.refresh_ideal_capacity_staging(&shifted_env);
        cached_ports.zero();
        fresh_ports.zero();
        cached
            .step(&shifted_env, Duration::from_secs(900), &mut cached_ports)
            .unwrap();
        fresh
            .step(&shifted_env, Duration::from_secs(900), &mut fresh_ports)
            .unwrap();
        assert_eq!(
            cached.telemetry().get(tk::SHR).map(f64::to_bits),
            fresh.telemetry().get(tk::SHR).map(f64::to_bits),
            "shifted conditions must invalidate the stage cache"
        );
        assert_eq!(
            cached_ports.electrical.net_active_w().to_bits(),
            fresh_ports.electrical.net_active_w().to_bits(),
        );

        // Checkpoint restore clears any cached stage evaluation and preserves
        // bit-for-bit parity on the next step.
        let blob = cached.save_state().unwrap();
        let mut restored = AirConditioner::new(cfg.clone());
        restored.init(&cfg, &shifted_env).unwrap();
        restored.prepare_control(&base_env);
        assert!(restored.preview_hvac_call(&base_env));
        restored.load_state(&blob).unwrap();
        assert!(
            restored.core.ideal_stage_cache.lock().unwrap().is_none(),
            "load_state must clear the ideal stage cache"
        );

        restored.prepare_control(&base_env);
        assert!(restored.preview_hvac_call(&base_env));
        assert!(
            restored.core.ideal_stage_cache.lock().unwrap().is_some(),
            "precondition: the preview warms the stage cache"
        );
        let continuity = cached
            .capture_continuity_state()
            .expect("the cooling unit captures continuity");
        restored
            .apply_continuity_state(&continuity)
            .expect("compatible continuity applies");
        assert!(
            restored.core.ideal_stage_cache.lock().unwrap().is_none(),
            "continuity reuse must clear the prior run's stage cache"
        );
    }

    mod discrete_cooling_staging_tests;
    mod dynamic_duct_tests;
}

#[cfg(test)]
mod defaults_tests {
    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{EnvironmentState, GridState, WeatherState, ZoneId, ZoneState};

    use super::{AirConditioner, CoolingCore};
    use crate::{
        CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig, HvacSetpointConfig,
    };

    fn make_env(zone_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.010,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 35.0,
                outdoor_humidity_ratio: 0.012,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// Build an `EnvironmentState` with a configurable zone temperature and time resolution.
    fn make_env_coarse(zone_temp_c: f64, time_res_s: i64, humidity_ratio: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 35.0,
                outdoor_humidity_ratio: 0.012,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(time_res_s),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn two_speed_config() -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 10_000.0,
                eir: 3.412_141_633 / 16.0,
                shr: Some(0.75),
                number_of_speeds: 2,
                stage_capacities_w: Some(vec![7_200.0, 10_000.0]),
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
                fraction_load_served: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[1,0,0,0,0,0]".into(),
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), "[1,0,0,0,0,0]".into());
        cfg
    }

    /// Build a typed central-AC config straight from JSON, so the curve fields
    /// ride the typed payload rather than test-only raw extras.
    fn typed_central_ac(data: serde_json::Value) -> EquipmentConfig {
        EquipmentConfig::with_payload(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            crate::config::ConfigPayload::Typed {
                type_name: "Central AC".to_string(),
                version: 1,
                data,
            },
        )
    }

    /// Typed stage declarations use the capacity ladder the cooler actually
    /// initializes, not a contradictory declared speed count.
    #[test]
    fn typed_stage_bounds_match_the_initialized_cooling_ladder() {
        let stage_bounds = || serde_json::json!({"bounds": {"ff_min": 0.6, "ff_max": 1.2}});
        let mismatched = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 0.25,
            "number_of_speeds": 2,
            "curves": {"stages": [stage_bounds(), stage_bounds()]}
        }));
        let mut eq = AirConditioner::new(mismatched.clone());
        let err = eq
            .init(&mismatched, &make_env(28.0))
            .expect_err("two curve stages cannot describe the single initialized capacity stage");
        assert!(err.to_string().contains("curves.stages"), "{err}");

        let broadcast = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 0.25,
            "number_of_speeds": 2,
            "curves": {"stages": [stage_bounds()]}
        }));
        let mut eq = AirConditioner::new(broadcast.clone());
        eq.init(&broadcast, &make_env(28.0))
            .expect("one curve stage still broadcasts to the initialized ladder");
    }

    /// A central-AC mini-split builds four fallback capacities even when its
    /// legacy `number_of_speeds` field stays at one; typed stages follow that
    /// effective ladder.
    #[test]
    fn typed_stage_bounds_follow_central_ac_mini_split_expansion() {
        let stage = || serde_json::json!({"bounds": {"ff_min": 0.6, "ff_max": 1.2}});
        let cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 0.25,
            "system_type": "mini-split",
            "curves": {"stages": [stage(), stage(), stage(), stage()]}
        }));
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &make_env(28.0))
            .expect("four typed stages match the four fallback capacities");
        assert_eq!(eq.core.hvac.config.cooling_capacities_w.len(), 4);
        assert_eq!(
            eq.core.hvac.config.stage_ff_bounds.as_ref().map(Vec::len),
            Some(4)
        );
    }

    /// An explicit typed `User` curve pair survives init: the AC path must not
    /// clobber it with the central-AC defaults.
    #[test]
    fn central_ac_preserves_explicit_user_biquadratic_curves() {
        let cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 3.412_141_633 / 16.0,
            "number_of_speeds": 2,
            "stage_capacities_w": [5_000.0, 10_000.0],
            "capacity_biquadratic_coeffs": "[[2.0,0,0,0,0,0],[3.0,0,0,0,0,0]]",
            "eir_biquadratic_coeffs": "[[0.5,0,0,0,0,0],[0.6,0,0,0,0,0]]",
        }));
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &make_env(28.0)).unwrap();

        let curves = &eq.core.hvac.config.biquadratic_coeffs;
        assert_eq!(curves.len(), 4, "the typed User pair must survive init");
        assert_eq!(curves[0][0], 2.0);
        assert_eq!(curves[1][0], 0.5);
        assert_eq!(curves[2][0], 3.0);
        assert_eq!(curves[3][0], 0.6);
        assert_eq!(
            eq.core.hvac.config.biquadratic_curve_source,
            crate::hvac::default_curves::BiquadraticCurveSource::User,
        );
    }

    /// Per-stage flow-fraction curves must match the initialized capacity
    /// table, not merely the declared speed count. A multi-speed declaration
    /// without a capacity table initializes one actual stage.
    #[test]
    fn central_ac_rejects_flow_fraction_curves_beyond_initialized_stage_table() {
        let cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 3.412_141_633 / 16.0,
            "number_of_speeds": 2,
            "cap_ff_coeffs": "[[0.5,0.5,0.0],[1.0,0.0,0.0]]",
        }));
        let mut eq = AirConditioner::new(cfg.clone());
        let err = eq
            .init(&cfg, &make_env(28.0))
            .expect_err("two flow-fraction curves on one initialized stage must fail");
        assert!(
            err.to_string().contains("equipment has 1 speed stage(s)"),
            "the error must name the initialized stage count, got: {err}"
        );
    }

    /// More biquadratic pairs than initialized stages are not a shared pair:
    /// the excess entries would be unreachable or silently clamped at runtime.
    #[test]
    fn central_ac_rejects_biquadratic_pairs_beyond_initialized_stage_table() {
        let cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 3.412_141_633 / 16.0,
            "number_of_speeds": 1,
            "capacity_biquadratic_coeffs": "[[2.0,0,0,0,0,0],[3.0,0,0,0,0,0]]",
            "eir_biquadratic_coeffs": "[[0.5,0,0,0,0,0],[0.6,0,0,0,0,0]]",
        }));
        let mut eq = AirConditioner::new(cfg.clone());
        let err = eq
            .init(&cfg, &make_env(28.0))
            .expect_err("two biquadratic pairs on one initialized stage must fail");
        assert!(
            err.to_string().contains("biquadratic_coeffs has 4 entries"),
            "the error must name the curve count, got: {err}"
        );
    }

    /// A typed central-AC config with no curves falls back to the central-AC
    /// default pair and reports it as the default source.
    #[test]
    fn central_ac_without_curves_uses_central_ac_defaults() {
        let cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 3.412_141_633 / 16.0,
            "number_of_speeds": 1,
        }));
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &make_env(28.0)).unwrap();

        assert_eq!(
            eq.core.hvac.config.biquadratic_coeffs,
            super::super::ac_config::default_cooling_curve_pair(false),
        );
        assert_eq!(
            eq.core.hvac.config.biquadratic_curve_source,
            crate::hvac::default_curves::BiquadraticCurveSource::Default,
        );
    }

    /// A single `User` biquadratic curve is duplicated for capacity and EIR,
    /// with the warning the old loader emitted: the AC path must not drop it.
    #[test]
    fn central_ac_single_user_curve_is_duplicated_for_capacity_and_eir() {
        let mut cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 3.412_141_633 / 16.0,
            "number_of_speeds": 1,
        }));
        cfg.test_extras_mut()
            .insert("biquadratic_coeffs".to_string(), "[[2.0,0,0,0,0,0]]".into());
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &make_env(28.0)).unwrap();

        assert_eq!(
            eq.core.hvac.config.biquadratic_coeffs,
            vec![
                [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [2.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            ],
            "a single User curve is duplicated for capacity and EIR"
        );
        assert_eq!(
            eq.core.hvac.config.biquadratic_curve_source,
            crate::hvac::default_curves::BiquadraticCurveSource::User,
        );
    }

    // Two-speed AC initialised without an explicit low_speed_capacity_fraction must
    // default to 0.72, matching the OCHRE/AHRI lookup table for 2-speed AC coolers.
    #[test]
    fn two_speed_ac_defaults_to_0_72_low_speed_capacity_fraction() {
        let cfg = two_speed_config();
        let mut eq = AirConditioner::new(cfg.clone());
        let env = make_env(28.0);
        eq.init(&cfg, &env).unwrap();

        assert!(
            (eq.core.hvac.config.low_speed_capacity_fraction - 0.72).abs() < 1e-12,
            "2-speed AC must default to low_speed_capacity_fraction=0.72 (OCHRE/AHRI default), got {}",
            eq.core.hvac.config.low_speed_capacity_fraction
        );
    }

    /// A 3-ton single-speed central AC with the startup ramp disabled, the
    /// fixture for the steady full-on SHR behaviour. The rated SHR seeds the
    /// stage Ao the coil solver evaluates against.
    fn three_ton_single_speed_ac() -> EquipmentConfig {
        typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_550.5,
            "eir": 3.412_141_633 / 16.0,
            "shr": 0.75,
            "number_of_speeds": 1,
            "startup_cd": 0.0,
            "airflow_m3_s_per_w": crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W,
        }))
    }

    /// A two-stage central AC whose stages carry distinct capacities and SHRs,
    /// so each stage's full-on capacity, airflow and Ao must reach its own coil
    /// evaluation. Fan heat is zero, keeping entering air identical across the
    /// bracket. Fractional interpolation is explicit so `eval_speed_frac`
    /// reaches the blend.
    fn two_stage_distinct_capacity_ac() -> EquipmentConfig {
        typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_000.0,
            "eir": 0.30,
            "number_of_speeds": 2,
            "speed_control_mode": "MultiSpeedInterpolated",
            "stage_capacities_w": [6_000.0, 10_000.0],
            "stage_eirs": [0.30, 0.30],
            "stage_shrs": [0.80, 0.60],
            "fan_power_w": 0.0,
            "startup_cd": 0.0,
            "airflow_m3_s_per_w": crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W,
        }))
    }

    /// The humidity ratio at a dry-bulb and relative humidity at standard
    /// pressure: the environment carries the ratio directly, so the tests
    /// build it with the standard psychrometric relation.
    fn humidity_ratio_at(t_db_c: f64, relative_humidity: f64) -> f64 {
        let p_pa = 101_325.0;
        let p_vap =
            relative_humidity * hares_physics::psychrometrics::saturation_pressure_pa(t_db_c);
        hares_physics::psychrometrics::EPSILON * p_vap / (p_pa - p_vap)
    }

    /// An initialised cooling core with the solver-driven ideal path disabled,
    /// so `duty_cycle` is the part-load ratio the test sets.
    fn cooling_core(cfg: &EquipmentConfig, env: &EnvironmentState) -> CoolingCore {
        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(cfg, env)
            .expect("the cooling core must initialise");
        core.use_ideal = false;
        core
    }

    /// The coil SHR is an intensive property: at fixed entering air and a
    /// fixed stage bracket, part-load ratio must not change it. The delivered
    /// sensible/latent split scales the same SHR by the delivered capacity, so
    /// a humid coil keeps removing latent heat at low PLR instead of collapsing
    /// to a sensible-only 0.95-1.00.
    #[test]
    fn part_load_shr_is_invariant_to_part_load_ratio() {
        let cfg = three_ton_single_speed_ac();
        let env = make_env_coarse(24.0, 60, humidity_ratio_at(24.0, 0.55));
        let mut core = cooling_core(&cfg, &env);

        core.hvac.runtime.duty_cycle = 0.20;
        let part_load = core.calculate_performance(&env, 1.0).unwrap();
        core.hvac.runtime.duty_cycle = 1.00;
        let full_load = core.calculate_performance(&env, 1.0).unwrap();

        assert!(
            (part_load.shr - full_load.shr).abs() < 1e-12,
            "the coil SHR is intensive: PLR 0.20 and 1.00 must evaluate the same \
             full-on SHR, got {} vs {}",
            part_load.shr,
            full_load.shr
        );
        assert!(
            (part_load.shr - 0.7506).abs() < 0.002,
            "a humid 3-ton coil at rated SHR 0.75 must hold SHR ~0.7506, got {}",
            part_load.shr
        );
        let total = part_load.sensible_cooling_w + part_load.latent_cooling_w;
        let latent_fraction = part_load.latent_cooling_w / total;
        assert!(
            (latent_fraction - 0.2494).abs() < 0.002,
            "the humid coil's latent fraction must be ~24.94%, got {latent_fraction:.4}"
        );
        assert!(
            (part_load.supply_temp_c - 13.42).abs() < 0.05,
            "the wet coil's supply air must be ~13.42 C, got {}",
            part_load.supply_temp_c
        );
    }

    /// A partial economizer credit reduces delivered DX capacity after SHR is
    /// evaluated. It must not feed that reduced capacity back into the coil
    /// calculation, change any of the full-on coil diagnostics, or leave the
    /// compressor runtime at its pre-economizer fraction.
    #[test]
    fn partial_economizer_credit_preserves_coil_and_scales_compressor_runtime() {
        let baseline_cfg = three_ton_single_speed_ac();
        let economizer_cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_550.5,
            "eir": 3.412_141_633 / 16.0,
            "shr": 0.75,
            "number_of_speeds": 1,
            "startup_cd": 0.0,
            "airflow_m3_s_per_w": crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W,
            "economizer": {
                "changeover_setpoint_c": 10.0,
                "damper": {
                    "minimum_oa_flow_m3_s": 0.0,
                    "design_oa_flow_m3_s": 0.1
                }
            }
        }));
        let mut env = make_env_coarse(26.0, 60, humidity_ratio_at(26.0, 0.55));
        env.weather.outdoor_temp_c = 9.0;
        env.weather.outdoor_humidity_ratio = 0.005;

        let mut baseline = cooling_core(&baseline_cfg, &env);
        baseline.hvac.runtime.duty_cycle = 1.0;
        let without_credit = baseline.calculate_performance(&env, 1.0).unwrap();
        let baseline_adp_c = baseline.last_adp_c;
        let baseline_bypass_factor = baseline.last_bypass_factor;

        let mut economizer = cooling_core(&economizer_cfg, &env);
        assert_eq!(
            economizer.update_control(&env),
            super::OperatingMode::Cooling
        );
        let with_credit = economizer.calculate_performance(&env, 1.0).unwrap();
        let baseline_capacity_w =
            without_credit.sensible_cooling_w + without_credit.latent_cooling_w;
        let economizer_capacity_w = with_credit.sensible_cooling_w + with_credit.latent_cooling_w;

        assert!(with_credit.economizer_credit_w > 0.0);
        assert!(
            economizer_capacity_w > 0.0 && economizer_capacity_w < baseline_capacity_w,
            "the fixture must apply a partial credit: baseline={baseline_capacity_w} W, \
             economizer={economizer_capacity_w} W"
        );
        assert_eq!(with_credit.shr, without_credit.shr);
        assert_eq!(with_credit.supply_temp_c, without_credit.supply_temp_c);
        assert_eq!(economizer.last_adp_c, baseline_adp_c);
        assert_eq!(economizer.last_bypass_factor, baseline_bypass_factor);
        let expected_rtf = without_credit.rtf * economizer_capacity_w / baseline_capacity_w;
        assert!(
            (with_credit.rtf - expected_rtf).abs() < 1e-12,
            "full-duty compressor RTF must scale by the residual DX fraction: expected \
             {expected_rtf}, got {}",
            with_credit.rtf
        );

        baseline.hvac.runtime.duty_cycle = 0.5;
        economizer.hvac.runtime.duty_cycle = 0.5;
        let part_load_without_credit = baseline.calculate_performance(&env, 1.0).unwrap();
        let part_load_with_credit = economizer.calculate_performance(&env, 1.0).unwrap();
        let part_load_baseline_w =
            part_load_without_credit.sensible_cooling_w + part_load_without_credit.latent_cooling_w;
        let part_load_economizer_w =
            part_load_with_credit.sensible_cooling_w + part_load_with_credit.latent_cooling_w;
        let expected_part_load_rtf =
            part_load_without_credit.rtf * part_load_economizer_w / part_load_baseline_w;
        assert!(part_load_with_credit.economizer_credit_w > 0.0);
        assert!(part_load_economizer_w > 0.0);
        assert!(
            (part_load_with_credit.rtf - expected_part_load_rtf).abs() < 1e-12,
            "cycling compressor RTF must scale by the residual DX fraction after PLF: \
             expected {expected_part_load_rtf}, got {}",
            part_load_with_credit.rtf
        );
    }

    /// Dry entering air has no latent load, so the coil solver saturates: the
    /// apparatus dew point clamps to the entering dry-bulb and SHR reaches 1.0
    /// without a special case.
    #[test]
    fn dry_entering_air_yields_saturation_shr() {
        let cfg = three_ton_single_speed_ac();
        let env = make_env_coarse(24.0, 60, humidity_ratio_at(24.0, 0.15));
        let mut core = cooling_core(&cfg, &env);
        core.hvac.runtime.duty_cycle = 1.0;

        let perf = core.calculate_performance(&env, 1.0).unwrap();
        assert_eq!(
            perf.shr, 1.0,
            "dry entering air must yield SHR 1.0 from the coil solver, got {}",
            perf.shr
        );
    }

    /// A fractional multi-speed bracket evaluates each stage's SHR at its own
    /// full-on capacity, airflow and Ao and blends them linearly, so the
    /// midpoint is the arithmetic mean of the two stage SHRs. The blend reuses
    /// the already-evaluated stage curve multipliers and allocates nothing.
    #[test]
    fn fractional_multi_speed_blends_stage_shr_linearly_without_allocating() {
        let cfg = two_stage_distinct_capacity_ac();
        let env = make_env_coarse(24.0, 60, humidity_ratio_at(24.0, 0.55));
        let mut core = cooling_core(&cfg, &env);
        core.hvac.runtime.duty_cycle = 1.0;
        core.hvac.runtime.last_speed_index = 0;

        let evaluate = |core: &mut CoolingCore, speed_index, speed_frac| {
            core.hvac.runtime.last_speed_index = speed_index;
            core.hvac.runtime.last_speed_frac = speed_frac;
            let perf = core.calculate_performance(&env, 1.0).unwrap();
            (perf, core.last_adp_c, core.last_bypass_factor)
        };
        let (low, low_adp_c, low_bypass_factor) = evaluate(&mut core, 0, 0.0);
        let (high, high_adp_c, high_bypass_factor) = evaluate(&mut core, 0, 1.0);
        let (discrete_high, discrete_high_adp_c, discrete_high_bypass_factor) =
            evaluate(&mut core, 1, 0.0);

        // Warm the path before the allocation bracket so the first call's
        // one-time state cannot be mistaken for a per-step site.
        let _ = evaluate(&mut core, 0, 0.5);
        let before = hares_types::alloc_count::thread_allocations()
            .expect("this crate's test build installs the counting allocator");
        let (mid, mid_adp_c, mid_bypass_factor) = evaluate(&mut core, 0, 0.5);
        let after = hares_types::alloc_count::thread_allocations()
            .expect("this crate's test build installs the counting allocator");

        assert!(
            (high.shr - low.shr).abs() > 0.05,
            "the fixture's stages must differ for the blend to be observable, got \
             shr_lo={} shr_hi={}",
            low.shr,
            high.shr
        );
        assert!(
            (mid.shr - 0.5 * (low.shr + high.shr)).abs() < 1e-12,
            "a 0.5 bracket weight must blend the stage SHRs linearly: mid={} \
             expected={}",
            mid.shr,
            0.5 * (low.shr + high.shr)
        );
        for (name, actual, expected) in [
            ("SHR", mid.shr, 0.5 * (low.shr + high.shr)),
            (
                "supply temperature",
                mid.supply_temp_c,
                0.5 * (low.supply_temp_c + high.supply_temp_c),
            ),
            (
                "apparatus dew point",
                mid_adp_c,
                0.5 * (low_adp_c + high_adp_c),
            ),
            (
                "bypass factor",
                mid_bypass_factor,
                0.5 * (low_bypass_factor + high_bypass_factor),
            ),
        ] {
            assert!(
                (actual - expected).abs() < 1e-12,
                "the midpoint {name} must blend linearly: actual={actual}, expected={expected}"
            );
        }
        for (name, fractional, discrete) in [
            ("SHR", high.shr, discrete_high.shr),
            (
                "supply temperature",
                high.supply_temp_c,
                discrete_high.supply_temp_c,
            ),
            ("apparatus dew point", high_adp_c, discrete_high_adp_c),
            (
                "bypass factor",
                high_bypass_factor,
                discrete_high_bypass_factor,
            ),
        ] {
            assert!(
                (fractional - discrete).abs() < 1e-12,
                "the bracket's high endpoint must continue into the next discrete stage: \
                 {name} fractional={fractional}, discrete={discrete}"
            );
        }

        // A fractional weight already at the top stage falls back to that
        // stage alone rather than indexing beyond the capacity or Ao tables.
        let (top, top_adp_c, top_bypass_factor) = evaluate(&mut core, 1, 0.5);
        assert_eq!(top.shr, discrete_high.shr);
        assert_eq!(top.supply_temp_c, discrete_high.supply_temp_c);
        assert_eq!(top_adp_c, discrete_high_adp_c);
        assert_eq!(top_bypass_factor, discrete_high_bypass_factor);
        assert_eq!(
            after - before,
            0,
            "the multi-speed SHR blend allocated {} times in the steady state",
            after - before
        );
    }

    /// A zero delivered capacity (the thermostat's latched hold or an
    /// economizer's free-cooling credit covering the whole stage load) skips
    /// the coil solver: no dehumidification, no coil temperature drop, and the
    /// diagnostics rest on the entering air.
    #[test]
    fn zero_delivered_capacity_skips_the_coil_solver() {
        let cfg = typed_central_ac(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 10_550.5,
            "eir": 3.412_141_633 / 16.0,
            "shr": 0.75,
            "number_of_speeds": 1,
            "startup_cd": 0.0,
            "fan_power_w": 0.0,
            "airflow_m3_s_per_w": crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W,
        }));
        let env = make_env_coarse(24.0, 60, humidity_ratio_at(24.0, 0.55));
        let mut core = cooling_core(&cfg, &env);
        core.hvac.runtime.duty_cycle = 0.0;

        let perf = core.calculate_performance(&env, 1.0).unwrap();

        assert_eq!(perf.shr, 1.0, "zero DX duty must publish SHR 1.0");
        assert_eq!(perf.sensible_cooling_w, 0.0);
        assert_eq!(perf.latent_cooling_w, 0.0);
        assert_eq!(
            perf.supply_temp_c, 24.0,
            "with no fan heat the entering air is the 24 C zone air; got {}",
            perf.supply_temp_c
        );
        assert_eq!(
            core.last_adp_c, 24.0,
            "the apparatus dew point is the entering air"
        );
        assert_eq!(
            core.last_bypass_factor, 1.0,
            "a coil that never runs bypasses all the air"
        );
    }
}

// Parity regression tests: select_variable_speed_cooling and
// HvacEquipment::select_multi_speed both delegate to interpolate_speed_stages.
// These tests verify that both paths produce identical SpeedSelection values for
// the same normalised load fractions and capacity stages.  If either caller is
// ever re-implemented without going through the shared function, a divergence
// will appear here first.
//
// The tests exercise select_variable_speed_cooling directly by constructing a
// minimal CoolingCore and overriding cooling_capacities_w after init.
#[cfg(test)]
mod speed_selection_parity_tests {
    use super::CoolingCore;
    use super::{AirConditioner, RoomAC};
    use crate::hvac::{HvacEquipment, HvacEquipmentType, SpeedControlMode, ThermostatMode};
    use crate::{
        CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig, HvacSetpointConfig,
        RoomAcConfig,
    };
    use hares_types::{EnvironmentState, GridState, WeatherState, ZoneId, ZoneState};

    fn minimal_env() -> EnvironmentState {
        use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 26.0,
                humidity_ratio: 0.010,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 35.0,
                outdoor_humidity_ratio: 0.012,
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
                .unwrap()
                .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// Build a CoolingCore with the given capacity stages and then override
    /// cooling_capacities_w directly so both sides use the same stage values.
    fn make_cooling_core(capacities_w: Vec<f64>) -> CoolingCore {
        let typed = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: *capacities_w.last().unwrap_or(&10_000.0),
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: capacities_w.len() as u8,
            stage_capacities_w: Some(capacities_w.clone()),
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                cooling_setpoint_c: Some(24.0),
                heating_setpoint_c: Some(18.0),
                heating_setpoint_source: None,
                cooling_setpoint_source: None,
                ..HvacSetpointConfig::default()
            },
            hysteresis_c: Some(1.0),
            airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: Some(0.0),
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        let mut cfg =
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed)
                .unwrap();
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[1,0,0,0,0,0]".into(),
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), "[1,0,0,0,0,0]".into());
        let env = minimal_env();
        let mut core = CoolingCore::new(cfg.clone(), false);
        core.init(&cfg, &env).unwrap();
        // Override capacities so the test controls the exact stage values.
        core.hvac.config.cooling_capacities_w = capacities_w;
        core
    }

    /// Build an HvacEquipment in MultiSpeedInterpolated/Cooling mode with the
    /// same capacity stages so we can call select_speed() (→ select_multi_speed).
    fn make_hvac_cooling(capacities_w: Vec<f64>) -> HvacEquipment {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::MultiSpeedInterpolated;
        hvac.config.cooling_capacities_w = capacities_w;
        hvac.thermostat_fsm.mode = ThermostatMode::Cooling;
        hvac
    }

    // Regression: select_variable_speed_cooling must produce the same
    // speed_index and speed_frac as select_multi_speed for every interior bracket.
    // If the two paths diverge this test will catch it.
    #[test]
    fn variable_speed_multi_speed_parity_interior_brackets() {
        // 4-stage: fractions [0.4, 0.6, 0.8, 1.0]
        let caps = vec![4_000.0, 6_000.0, 8_000.0, 10_000.0];
        let mut core = make_cooling_core(caps.clone());
        let mut hvac = make_hvac_cooling(caps);

        let probes: &[(f64, &str)] = &[
            (0.5, "between stage 0-1"),
            (0.7, "between stage 1-2"),
            (0.9, "between stage 2-3"),
        ];
        for &(frac, label) in probes {
            let vs = core.select_variable_speed_cooling(frac);
            let ms = hvac.select_speed(frac);
            assert_eq!(
                vs.speed_index, ms.speed_index,
                "{label}: speed_index mismatch — variable_speed={} multi_speed={}",
                vs.speed_index, ms.speed_index
            );
            assert!(
                (vs.speed_frac - ms.speed_frac).abs() < 1e-12,
                "{label}: speed_frac mismatch — variable_speed={} multi_speed={}",
                vs.speed_frac,
                ms.speed_frac
            );
            assert_eq!(
                vs.part_load_ratio, ms.part_load_ratio,
                "{label}: part_load_ratio mismatch — variable_speed={} multi_speed={}",
                vs.part_load_ratio, ms.part_load_ratio
            );
        }
    }

    // Regression: below the lowest stage, PLR computation must agree between paths.
    #[test]
    fn variable_speed_multi_speed_parity_below_lowest_stage() {
        let caps = vec![4_000.0, 6_000.0, 8_000.0, 10_000.0];
        let mut core = make_cooling_core(caps.clone());
        let mut hvac = make_hvac_cooling(caps);

        let load = 0.3; // below cap_frac[0]=0.4
        let vs = core.select_variable_speed_cooling(load);
        let ms = hvac.select_speed(load);

        assert_eq!(vs.speed_index, 0);
        assert_eq!(vs.speed_frac, 0.0);
        // PLR = 0.3 / 0.4 = 0.75 for both paths.
        assert!(
            (vs.part_load_ratio - ms.part_load_ratio).abs() < 1e-12,
            "PLR below lowest stage must agree: variable_speed={} multi_speed={}",
            vs.part_load_ratio,
            ms.part_load_ratio
        );
    }

    // Regression: at full load both paths must return the last index.
    #[test]
    fn variable_speed_multi_speed_parity_at_full_load() {
        let caps = vec![4_000.0, 6_000.0, 8_000.0, 10_000.0];
        let mut core = make_cooling_core(caps.clone());
        let mut hvac = make_hvac_cooling(caps);

        let vs = core.select_variable_speed_cooling(1.0);
        let ms = hvac.select_speed(1.0);

        assert_eq!(vs.speed_index, ms.speed_index, "top-speed index must agree");
        assert_eq!(vs.speed_frac, 0.0);
        assert_eq!(vs.part_load_ratio, 1.0);
        assert_eq!(ms.part_load_ratio, 1.0);
    }

    #[test]
    fn room_ac_explicit_shr_used_not_derived_default() {
        // When shr is explicitly set, the derived default must not be used.
        let cfg = EquipmentConfig::from_typed(
            "RAC".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 3.412_141_633 / 10.0,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: None,
                shr: Some(0.65),
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        let env = minimal_env();
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        assert!(
            (eq.core.rated_shr - 0.65).abs() < 1e-12,
            "explicit shr=0.65 must be used, got {}",
            eq.core.rated_shr
        );
    }

    #[test]
    fn room_ac_default_shr_matches_derived_value() {
        // Without explicit SHR, the room AC must derive SHR from airflow
        // using the EnergyPlus auto-sizing formula.
        let cfg = EquipmentConfig::from_typed(
            "RAC".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 3.412_141_633 / 10.0,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: None,
                shr: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        let env = minimal_env();
        let mut eq = RoomAC::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        // At room AC airflow (320 CFM/ton), EnergyPlus auto-sizing predicts SHR ≈ 0.69.
        assert!(
            (eq.core.rated_shr - 0.69).abs() < 0.01,
            "room AC default SHR should be ~0.69, got {}",
            eq.core.rated_shr
        );
    }

    #[test]
    fn room_ac_and_central_ac_default_shr_differ() {
        // Room AC and central AC must have distinct default SHR values
        // because they operate at different airflow-per-ton ratios.
        // Room AC (lower airflow) → lower SHR.
        // Central AC (higher airflow) → higher SHR.
        let room_cfg = EquipmentConfig::from_typed(
            "RAC".to_string(),
            "Room AC".to_string(),
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_500.0,
                eir: 3.412_141_633 / 10.0,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: None,
                shr: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        let central_cfg = EquipmentConfig::from_typed(
            "CAC".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 8_000.0,
                eir: 3.412_141_633 / 10.0,
                shr: None,
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: Some(24.0),
                    heating_setpoint_c: Some(18.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_source: None,
                    ..HvacSetpointConfig::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: None,
                fraction_load_served: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap();
        let env_state = minimal_env();
        let mut room_eq = RoomAC::new(room_cfg.clone());
        room_eq.init(&room_cfg, &env_state).unwrap();
        let mut central_eq = AirConditioner::new(central_cfg.clone());
        central_eq.init(&central_cfg, &env_state).unwrap();

        let room_shr = room_eq.core.rated_shr;
        let central_shr = central_eq.core.rated_shr;

        assert!(
            room_shr < central_shr,
            "room AC default SHR ({room_shr}) must be less than central AC default SHR ({central_shr})"
        );
        assert!(
            room_shr > 0.0,
            "room AC default SHR must be positive, got {room_shr}"
        );
        assert!(
            central_shr > 0.0,
            "central AC default SHR must be positive, got {central_shr}"
        );
    }

    /// Build a CoolingCore config with custom stage capacities and interleaved
    /// biquadratic curves via the split capacity/EIR keys.
    fn multi_speed_ac_config(
        n_speeds: u8,
        capacities_w: Vec<f64>,
        n_cap_curves: usize,
        n_eir_curves: usize,
    ) -> EquipmentConfig {
        let typed = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: *capacities_w.last().unwrap_or(&10_000.0),
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: n_speeds,
            stage_capacities_w: Some(capacities_w),
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                cooling_setpoint_c: Some(24.0),
                heating_setpoint_c: Some(18.0),
                heating_setpoint_source: None,
                cooling_setpoint_source: None,
                ..HvacSetpointConfig::default()
            },
            hysteresis_c: Some(1.0),
            airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: crate::DuctConfig::default(),
            system_type: None,
            startup_cd: Some(0.0),
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        let mut cfg =
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed)
                .unwrap();
        let single_cap = format!(
            "[{}]",
            std::iter::repeat_n("[0.8,0,0,0,0,0]", n_cap_curves)
                .collect::<Vec<_>>()
                .join(",")
        );
        cfg.test_extras_mut()
            .insert("capacity_biquadratic_coeffs".to_string(), single_cap.into());
        let single_eir = format!(
            "[{}]",
            std::iter::repeat_n("[1.2,0,0,0,0,0]", n_eir_curves)
                .collect::<Vec<_>>()
                .join(",")
        );
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".to_string(), single_eir.into());
        cfg
    }

    #[test]
    fn init_rejects_partial_per_stage_biquadratic_curves_ac() {
        // 4 speed stages, 2 capacity curves + 2 EIR curves → interleaved = 4 entries (2 pairs).
        // n_coeffs=4, n_speeds=4, 4>2 && 4<8 → rejected.
        let cfg = multi_speed_ac_config(4, vec![3_000.0, 5_000.0, 7_000.0, 10_000.0], 2, 2);
        let mut core = CoolingCore::new(cfg.clone(), false);
        let env = minimal_env();
        let result = core.init(&cfg, &env);
        assert!(
            result.is_err(),
            "4 speeds with 2 cap+2 eir curves (2 pairs) must be rejected"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("cap+EIR pair"),
            "error must describe cap+EIR pairs; got: {err}"
        );
    }

    #[test]
    fn init_accepts_shared_biquadratic_pair_for_multi_speed_ac() {
        // 4 speed stages, 1 capacity + 1 EIR → interleaved = 2 entries (1 pair).
        // n_coeffs=2 → accepted (shared pair across all stages).
        let cfg = multi_speed_ac_config(4, vec![3_000.0, 5_000.0, 7_000.0, 10_000.0], 1, 1);
        let mut core = CoolingCore::new(cfg.clone(), false);
        let env = minimal_env();
        core.init(&cfg, &env).unwrap();
    }

    #[test]
    fn init_accepts_full_per_stage_biquadratic_curves_ac() {
        // 4 speed stages, 4 capacity + 4 EIR → interleaved = 8 entries (4 pairs).
        // n_coe*2=8 → accepted.
        let cfg = multi_speed_ac_config(4, vec![3_000.0, 5_000.0, 7_000.0, 10_000.0], 4, 4);
        let mut core = CoolingCore::new(cfg.clone(), false);
        let env = minimal_env();
        core.init(&cfg, &env).unwrap();
    }
}
