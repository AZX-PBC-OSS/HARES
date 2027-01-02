//! Heat-pump heater variants (ASHP and MSHP).

use std::borrow::Cow;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentHealthCounts, EquipmentId, ExecutionStage, FuelPower, FuelType,
    HaresError, HvacControllerSnapshot, HvacControllerUpdate, OperatingMode, PortContribution,
    PortDeclaration, PortSlots, ResolvedHvacController, Telemetry, TelemetrySlotCache,
    ThermalCategory, Warning, demand_response_command,
};
use serde::{Deserialize, Serialize};

use hares_types::telemetry_keys as tk;

use crate::{
    Equipment, EquipmentConfig, ThermostatSetpointState, load_versioned, try_save_versioned,
};

use super::super::{
    HvacEquipment, HvacEquipmentType, RuntimeSetpointOverride, SpeedControlMode, SpeedSelection,
    ThermostatMode,
    ac_config::HeatPumpHeaterConfig,
    crankcase::{
        ASHP_CRANKCASE_HEATER_THRESHOLD_C, DEFAULT_CRANKCASE_HEATER_W,
        DEFAULT_MSHP_CRANKCASE_HEATER_W, MSHP_CRANKCASE_HEATER_THRESHOLD_C, crankcase_power_w,
    },
    duct_distribution::{
        DuctDistributionInputs, DuctDistributionSnapshot, DuctSeason, DynamicDuctResolution,
    },
    helpers::{
        HvacHelperTelemetryCaches, lookup_zone, outage_forces_off, publish_high_side_curve_clamp,
        register_ebm_telemetry_keys, resolve_setpoints_for_control_shortcut, served_zone_ports,
        step_equivalent_battery, unavailable_period_forces_off, write_ebm_telemetry,
    },
    thermostat::DrSetpoint,
};
mod defrost_availability;
mod dynamic_duct;

use super::constants::{
    DEFAULT_BACKUP_CAPACITY_W, DEFAULT_BACKUP_EIR, DEFAULT_ER_HARD_LOCKOUT_TIME_S,
    DEFAULT_ER_LOCKOUT_TEMP_C, DEFAULT_ER_SETPOINT_DEADBAND_OFFSET,
    DEFAULT_ER_SETPOINT_OFFSET_MULTIPLIER, DEFAULT_HEATING_CAPACITY_W, DEFAULT_HEATING_EIR,
    DEFAULT_HP_LOCKOUT_HYSTERESIS_C, DEFAULT_HP_LOCKOUT_TEMP_C, DEFAULT_MIN_COMPRESSOR_FRACTION,
    DEFAULT_MIN_ER_CYCLE_TIME_S, MAX_OAT_SUPPLEMENTAL_C, MSHP_PAN_HEATER_DEFAULT_KW,
    MSHP_PAN_HEATER_DEFAULT_TEMP_C,
};
use super::defrost::{
    DefrostConfig, DefrostControl, DefrostCycleTracker, DefrostResult, DefrostStrategy,
    resistive_defrost_destination,
};
use super::heater_config::{default_heater_telemetry, heater_telemetry_fields};
use super::mini_split::mini_split_fallback_capacity_ratios;
use crate::config::{constructor_equipment_id, constructor_zone_id};
use defrost_availability::{HpCurveSelection, StepDefrost, StepDefrostDelivery};
use dynamic_duct::{DynamicHeaterDecision, DynamicHeaterOutcome, DynamicHeaterStaging};
use hares_physics::constants::KW_TO_W;
use hares_physics::ground::SourceTemperature;

fn eir_from_backup_fuel(fuel: Option<FuelType>) -> f64 {
    match fuel {
        Some(
            FuelType::Gas
            | FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        ) => 1.0 / 0.80,
        _ => DEFAULT_BACKUP_EIR,
    }
}

fn fuel_type_from_backup_fuel(fuel: Option<FuelType>) -> Option<FuelType> {
    match fuel {
        Some(
            FuelType::Gas
            | FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        ) => fuel,
        _ => None,
    }
}

/// Whether the ASHP control trace is enabled: the debug environment
/// variable is read once per process and cached, so the per-step control
/// resolution pays one atomic load instead of an environ lock per read.
/// Set `HARES_DEBUG_ASHP_CONTROL` in the environment before the run to
/// enable the trace; the read is settled by the first heat-pump step and
/// later environment changes have no effect.
fn ashp_control_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("HARES_DEBUG_ASHP_CONTROL").is_ok())
}

#[derive(Clone, Copy)]
enum HeaterVariant {
    Ashp,
    Minisplit,
    Gshp,
    Wshp,
}

pub struct ASHPHeater {
    core: HeatPumpHeaterCore,
}

pub struct MinisplitHeater {
    core: HeatPumpHeaterCore,
}

struct HeatPumpHeaterCore {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    hvac: HvacEquipment,
    operating_mode: OperatingMode,
    source_temp: SourceTemperature,
    defrost_config: DefrostConfig,
    hp_lockout_temp_c: f64,
    hp_lockout_hysteresis_c: f64,
    hp_available: bool,
    er_lockout_temp_c: f64,
    /// EnergyPlus supplemental-ER upper OAT bound. ER is blocked when OAT exceeds
    /// this threshold; the heat pump alone is deemed sufficient. Hard cap: 21°C.
    max_oat_supplemental_c: f64,
    er_setpoint_offset_c: f64,
    min_er_cycle_time_s: f64,
    backup_capacity_w: f64,
    backup_eir: f64,
    backup_fuel_type: Option<FuelType>,
    /// Number of discrete ER backup heating stages (1 = binary on/off, 2–4 = multi-stage).
    er_stages: u8,
    /// Per-stage ER capacity [W] = `backup_capacity_w / er_stages`.
    /// When `er_stages = 1`, this equals `backup_capacity_w` (binary full-rated).
    er_stage_capacity_w: f64,
    pan_heater_w: f64,
    pan_heater_temp_c: f64,
    pan_heater_on: bool,
    variant: HeaterVariant,
    run_time_s: f64,
    cycle_on_steps: u64,
    cycle_off_steps: u64,
    defrost_active: bool,
    defrost_time_fraction: f64,
    defrost_accumulator_s: f64,
    defrost_cycle_tracker: DefrostCycleTracker,
    last_er_off_at: Option<DateTime<FixedOffset>>,
    er_was_on: bool,
    /// Previous BASE heating setpoint (without DR offset) -- used to detect
    /// user-initiated setpoint increases that trigger ER hard lockout. Comparing
    /// against the base setpoint prevents DR expiry (which raises the effective
    /// setpoint back to base) from falsely triggering the lockout.
    prev_base_setpoint: f64,
    /// Remaining hard-lockout time [s]. Set to `er_hard_lockout_time_s` when the
    /// setpoint is raised; decrements each step; ER is blocked while > 0.
    /// OCHRE HVAC.py: ER hard lockout after setpoint increase prevents expensive
    /// resistance heating when the heat pump can handle the ramp.
    er_lockout_remaining_s: f64,
    /// Duration of the ER hard lockout [s] after a setpoint increase.
    er_hard_lockout_time_s: f64,
    /// Duration of the ER soft lockout [s]: the post-hard hold keeping
    /// the backup element off while the zone temperature still rises.
    /// Defaults to the hard lockout's own value (OCHRE HVAC.py:1216,
    /// `Backup Soft Lockout Time` defaulting to `Backup Lockout Time`);
    /// a configured value below the hard one clamps up to it.
    er_soft_lockout_time_s: f64,
    /// Previous zone temperature for soft-lockout detection.
    /// OCHRE HVAC.py: two-stage lockout -- after hard lockout expires, ER stays off
    /// while zone temp is still rising (heat pump is winning).
    prev_zone_temp_c: f64,
    /// Whether the ER soft lockout is currently active.
    er_soft_lockout: bool,
    /// Elapsed time [s] that the soft lockout has been continuously active.
    /// Used to force-release the soft lockout after `er_soft_lockout_time_s`
    /// to prevent it from holding indefinitely.
    soft_lockout_elapsed_s: f64,
    /// The current step's resolved ER lockout eligibility (hard lockout and
    /// soft latch combined). `prepare_control` resolves it for the Step 1c
    /// preview and the Step 1e delivery predicate; the committing
    /// `resolve_control` overwrites it with the decision it applies, which the
    /// Step 2c delivery predicate and staging refresh read. Transient: never
    /// checkpointed.
    step_er_allowed_by_lockout: bool,
    /// Heating-side sensible heat ratio. Default 1.0 (all-sensible) per OCHRE
    /// HVAC.py:458-462. When < 1.0, reverse-cycle defrost produces a small
    /// positive latent gain from indoor-coil surface moisture.
    heating_shr: f64,

    // --- Ground-loop circulation pump (GSHP only) ---
    pump_loop_depth_m: f64,
    pump_pipe_diameter_m: f64,
    pump_flow_rate_m3_per_s: f64,
    pump_efficiency: f64,
    pump_motor_efficiency: f64,
    pump_system_head_loss_m: f64,

    // --- Ideal capacity (solver-driven) ---
    use_ideal: bool,
    ideal_capacity_w: f64,
    /// Whether an `IdealCapacity` signal arrived this step. The capacity's
    /// own field clears at each step's end (a stale capacity must never
    /// deliver), so a zero reading cannot distinguish "the solve requested
    /// no heat" from "no signal arrived"; this flag carries the
    /// distinction, and an arrived zero (or wrong-sign) request is
    /// authoritative outside an active forced heating call. Per-step
    /// bookkeeping, not checkpoint state: it clears
    /// at every step's end, so a restore always finds it false.
    ideal_capacity_signal_arrived: bool,

    // --- External control signals (sticky) ---
    /// DutyCycle override fraction [0..1]; 1.0 = no effect (sticky).
    ctrl_duty_cycle: f64,
    /// PowerLimit [kW]; f64::INFINITY = no limit (sticky).
    ctrl_power_limit_w: f64,
    /// ModeOverride; None = no override (sticky).
    ctrl_mode_override: Option<OperatingMode>,

    // --- Transient signals (reset each step) ---
    /// LoadFraction [0..1]; 1.0 = no effect (transient -- resets to 1.0 each step).
    ctrl_load_fraction: f64,

    // --- Demand response state ---
    /// DR-induced setpoint offset [°C] added to effective setpoint.
    dr_setpoint_offset_c: f64,
    /// DR-induced load fraction multiplier [0..1].
    dr_load_fraction: f64,
    /// DR-induced duty cycle override [0..1]; 1.0 = no effect.
    dr_duty_cycle: f64,
    /// Remaining DR event duration [s]; None = persistent until cleared.
    dr_duration_remaining_s: Option<f64>,
    /// Current DR level (for telemetry).
    dr_level: DRLevel,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// applies to the compressor component (class default pf 0.84, or a
    /// user `"zip"` override), whose real polynomial scales the
    /// compressor's draw at the bus voltage through the recorded deep-sag
    /// form (as fitted: the recorded Hajagos & Danai row); Q comes from
    /// `ZipLoad::reactive_var` per component (see `hvac::reactive`). ER
    /// backup, pan heater, and resistive defrost elements are resistive
    /// (pf 1.0) and contribute Q ≡ 0.
    zip: hares_physics::zip::ResolvedZip,
    /// The indoor blower / outdoor fan motor component's REACTIVE row (pf
    /// 0.87), derived at init via `hvac::reactive::secondary_motor_zip`:
    /// the reactive sum's surface, the unit-level pf = 0.0 sentinel
    /// included. The fan's REAL response never consults this row; it
    /// evaluates the physical `hvac::reactive::FAN_MOTOR_ZIP` row.
    fan_zip: hares_physics::zip::ZipLoad,
    /// The ground/water-loop circulation pump motor component's REACTIVE
    /// row (pf 0.84), derived at init via
    /// `hvac::reactive::secondary_motor_zip`. Only GSHP and WSHP variants
    /// draw pump power. The reactive sum's surface, the unit-level
    /// pf = 0.0 sentinel included; the pump's REAL response never consults
    /// this row (it evaluates the physical `LOOP_PUMP_ZIP` row).
    pump_zip: hares_physics::zip::ZipLoad,
    /// Memos of `zip.pf`, `fan_zip.pf`, and `pump_zip.pf`'s tangents,
    /// refreshed when the owning rows are (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    fan_zip_pf_cache: hares_physics::zip::PowerFactorCache,
    pump_zip_pf_cache: hares_physics::zip::PowerFactorCache,
    /// The moment's nominal component draw of the most recent step (W, the
    /// final components' pre-scaling sum at the reference voltage): the
    /// premise aggregate's weight for
    /// this unit, which un-scales the stepped draw through the assembled
    /// response it reports. `None` when the step drew nothing (or no finite
    /// positive nominal exists, e.g. a de-energized bus).
    last_nominal_draw_w: Option<f64>,
    /// The most recent successful step's electric-resistance backup power
    /// [W]. Transient: cleared by `init` and `load_state` and by the start
    /// of every `step`, set only when the step commits, and never
    /// serialized into the checkpoint. The observation vocabulary's
    /// `aux_strip_frac` reads it through
    /// [`Equipment::aux_strip_power_and_rating_w`]; a `None` numerator
    /// fails closed to `NaN`, so a stale fraction can never be reported
    /// before the first step or after a restore.
    last_backup_er_w: Option<f64>,
    /// Rated crankcase heater power [W]. Air-source variants default to
    /// 50 W (ASHP) or 15 W (MSHP); ground- and water-source variants disable
    /// the heater.
    crankcase_rated_w: f64,
    /// Outdoor temperature threshold [C] below which the crankcase heater
    /// activates.
    crankcase_threshold_c: f64,
    /// Optional outdoor-temperature capacity curve coefficients `[c0, c1, c2]`.
    crankcase_capacity_curve: Option<[f64; 3]>,
    /// Served crankcase heater draw of the most recent step [W]. Transient:
    /// cleared by `init`, `load_state`, and the start of every step.
    crankcase_heater_w: f64,
    /// Paired cooling compressor's runtime fraction forwarded for the current
    /// step's interlock. Transient, cleared when the step computes.
    companion_compressor_rtf: f64,
    /// The explicit physical compressor-pair identifier stored at init.
    compressor_pair_id: Option<String>,
    telemetry_caches: HeaterTelemetryCaches,
}

/// Slot caches for the heat-pump heater's hot-loop telemetry writes and the
/// shared HVAC helper channels, so a steady-state step resolves each dense
/// slot without hashing its key. A schema change (re-init or restore)
/// refreshes a cache in place.
#[derive(Debug, Default)]
struct HeaterTelemetryCaches {
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    thermal_output_w: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
    speed_index: TelemetrySlotCache,
    defrost_active: TelemetrySlotCache,
    cop: TelemetrySlotCache,
    runtime_fraction: TelemetrySlotCache,
    compressor_kw: TelemetrySlotCache,
    crankcase_kw: TelemetrySlotCache,
    main_power_kw: TelemetrySlotCache,
    duct_loss_w: TelemetrySlotCache,
    duct_infiltration_w: TelemetrySlotCache,
    defrost_time_fraction: TelemetrySlotCache,
    defrost_extra_power_w: TelemetrySlotCache,
    defrost_q_w: TelemetrySlotCache,
    defrost_capacity_multiplier: TelemetrySlotCache,
    defrost_cycle_state: TelemetrySlotCache,
    defrost_accumulated_frost_s: TelemetrySlotCache,
    defrost_elapsed_s: TelemetrySlotCache,
    heating_setpoint_c: TelemetrySlotCache,
    cooling_setpoint_c: TelemetrySlotCache,
    schedule_heating_setpoint_c: TelemetrySlotCache,
    schedule_cooling_setpoint_c: TelemetrySlotCache,
    runtime_heating_setpoint_c: TelemetrySlotCache,
    runtime_cooling_setpoint_c: TelemetrySlotCache,
    fan_kw: TelemetrySlotCache,
    pump_power_kw: TelemetrySlotCache,
    backup_er_kw: TelemetrySlotCache,
    pan_heater_kw: TelemetrySlotCache,
    hp_capacity_w: TelemetrySlotCache,
    er_capacity_w: TelemetrySlotCache,
    er_stages_on: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
    max_capacity_fraction: TelemetrySlotCache,
    cap_ratio: TelemetrySlotCache,
    cap_ratio_raw: TelemetrySlotCache,
    eir_ratio: TelemetrySlotCache,
    heating_latent_w: TelemetrySlotCache,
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
    #[cfg(feature = "observe")]
    zone_rising: TelemetrySlotCache,
    helpers: HvacHelperTelemetryCaches,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HeaterState {
    mode: ThermostatMode,
    duty_cycle: f64,
    last_mode_switch_at: Option<DateTime<FixedOffset>>,
    mode_start_at: Option<DateTime<FixedOffset>>,
    runtime_setpoints: Option<RuntimeSetpointOverride>,
    operating_mode: OperatingMode,
    run_time_s: f64,
    cycle_on_steps: u64,
    cycle_off_steps: u64,
    defrost_active: bool,
    defrost_time_fraction: f64,
    defrost_accumulator_s: f64,
    defrost_cycle_tracker: DefrostCycleTracker,
    pan_heater_on: bool,
    last_er_off_at: Option<DateTime<FixedOffset>>,
    plf_state: f64,
    last_speed_index: usize,
    last_speed_frac: f64,
    electric_w: f64,
    /// The moment's assembled base (the final components' pre-scaling sum),
    /// the pair to `electric_w`.
    last_nominal_draw_w: Option<f64>,
    thermal_output_w: f64,
    speed_index: f64,
    prev_base_setpoint: f64,
    er_lockout_remaining_s: f64,
    prev_zone_temp_c: f64,
    er_soft_lockout: bool,
    soft_lockout_elapsed_s: f64,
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
    max_oat_supplemental_c: f64,
    hp_available: bool,
    er_was_on: bool,
    startup_c_d: f64,
    startup_time_since_start_min: f64,
    startup_was_on: bool,
    startup_reset_count: u64,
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
// Version 4: added `startup_c_d`, `startup_time_since_start_min`, `startup_was_on`
// for startup ramp persistence across checkpoint restart.
// Version 5: added `last_nominal_draw_w`, the assembled base that un-scales the
// checkpointed moment draw for the premise aggregate.
// Version 6: `thermal_output_w` persists the served (post-DSE) delivery; a v5
// blob carries gross magnitudes and is refused.
// Version 7: the declared load fraction no longer scales the served surfaces
// (the sequential allocator sets the served share), so a v6 blob's magnitudes
// are not the values this build writes and are refused.
// Version 8: added `plf_state` so restore-instant PLF telemetry matches the
// committed step across both ideal full-on discrete brackets and standalone or
// forced full-duty runs; a v7 blob omits it and is refused.
// Version 9: added the controller snapshot (metadata plus configured
// hysteresis) beside the runtime event band; restore validates it with the
// band and the demand-response timer before mutating any state.
// Version 10: added the postcard-safe duct-distribution snapshot beside the
// runtime state; a v9 blob is refused.
// Version 11: added `startup_reset_count` so a restored unit's startup timer
// counter matches the continuous run; a v10 blob is refused.
const HEATER_CHECKPOINT_VERSION: u32 = 11;

#[derive(Clone, Copy)]
struct HeaterControl {
    hp_on: bool,
    er_on: bool,
    speed_index: usize,
    speed_frac: f64,
    duty_cycle: f64,
}

impl HeaterControl {
    fn off() -> Self {
        Self {
            hp_on: false,
            er_on: false,
            speed_index: 0,
            speed_frac: 0.0,
            duty_cycle: 0.0,
        }
    }
}

/// One step's ER lockout decision, resolved purely from the step's setpoint and
/// zone trend without advancing either clock or latch. `resolve_control`
/// applies it for the committing pass; `prepare_control` resolves the same
/// decision for the Step 1c preview and the Step 1e delivery predicate.
#[derive(Clone, Copy)]
struct ErLockoutDecision {
    /// The hard-lockout timer after this step's arm and decrement.
    remaining_s: f64,
    /// The soft-latch state after this step's evaluation.
    soft_lockout: bool,
    /// The soft-latch elapsed clock after this step's evaluation.
    soft_elapsed_s: f64,
    /// Whether the resolved state permits ER this step (hard lockout and soft
    /// latch combined).
    allowed: bool,
}

#[derive(Clone, Copy)]
struct HeaterStep {
    thermal_output_w: f64,
    /// Full-on sensible airstream heat matching the committed average output
    /// and runtime composition, used by the dynamic duct forward model.
    on_cycle_sensible_w: f64,
    electric_w: f64,
    /// Compressor-only electric power [W], excluding fan, ER backup, and pan heater.
    /// Used for COP per AHRI/SEER convention.
    compressor_w: f64,
    fan_w: f64,
    backup_er_w: f64,
    pan_heater_w: f64,
    /// Compressor-coil heat, excluding any resistive-defrost zone share.
    hp_capacity_w: f64,
    /// Backup and resistive-defrost element heat.
    er_capacity_w: f64,
    /// Backup-element heat, excluding any resistive-defrost zone share.
    backup_thermal_w: f64,
    /// Number of ER stages active (0 when ER is off or when fan heat already
    /// covers the ideal-mode residual; in ideal mode this is the minimum stage
    /// count covering the continuous residual `backup_thermal_w`, not a
    /// quantized heat output).
    er_stages_on: u8,
    defrost_active: bool,
    defrost_time_fraction: f64,
    defrost_extra_power_w: f64,
    defrost_q_w: f64,
    defrost_capacity_multiplier: f64,
    /// Fuel consumption [W] when backup heater burns gas/propane/oil.
    /// Zero when backup is electric or not running.
    fuel_w: f64,
    /// Biquadratic capacity correction ratio at current conditions.
    cap_ratio: f64,
    /// Raw biquadratic capacity output before non-negative output clamp.
    /// Captures the pre-clamp value so telemetry consumers can detect when
    /// clamping occurred (e.g. cold-climate simulations below −30 °C outdoor).
    cap_ratio_raw: f64,
    /// Biquadratic EIR correction ratio at current conditions (pre-PLF).
    eir_ratio: f64,
    /// Latent gain to zone [W]. Zero during normal heating; positive during
    /// reverse-cycle defrost when heating_shr < 1.0 (indoor-coil surface moisture).
    latent_gain_w: f64,
    /// Ground-loop circulation pump electrical power [W]. GSHP only; zero
    /// for air-source equipment.
    pump_w: f64,
    /// Served crankcase heater electrical power [W].
    crankcase_w: f64,
    /// The moment's assembled base (the final components' pre-scaling sum),
    /// committed by the outer step once all its fallible work has succeeded.
    nominal_draw_w: Option<f64>,
}

impl ASHPHeater {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        Self {
            core: HeatPumpHeaterCore::new(config, HeaterVariant::Ashp),
        }
    }
}

impl MinisplitHeater {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        Self {
            core: HeatPumpHeaterCore::new(config, HeaterVariant::Minisplit),
        }
    }
}

pub struct GshpHeater {
    core: HeatPumpHeaterCore,
}

impl GshpHeater {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        Self {
            core: HeatPumpHeaterCore::new(config, HeaterVariant::Gshp),
        }
    }
}

pub struct WshpHeater {
    core: HeatPumpHeaterCore,
}

impl WshpHeater {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        Self {
            core: HeatPumpHeaterCore::new(config, HeaterVariant::Wshp),
        }
    }
}

impl Equipment for HeatPumpHeaterCore {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.hvac.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
        Some(self.hvac.uses_load_to_setpoint_control())
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        crate::validate_equipment_signal(self, signal)
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        Some(self.hvac.hvac_controller())
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        let supports_remote_dr = self
            .descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE);
        self.hvac
            .prepare_hvac_controller_update(update, supports_remote_dr)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        let supports_remote_dr = self
            .descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE);
        self.hvac.apply_hvac_controller(update, supports_remote_dr)
    }

    fn supports_duct_sealing(&self) -> bool {
        self.hvac.supports_duct_sealing()
    }

    fn duct_distribution(&self) -> Option<hares_types::ResolvedDuctDistribution> {
        self.hvac.duct_distribution()
    }

    fn prepare_duct_sealing_update(
        &self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<hares_types::ResolvedDuctDistribution> {
        self.hvac.prepare_duct_sealing_update(update)
    }

    fn apply_duct_sealing(
        &mut self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<bool> {
        let changed = self.hvac.apply_duct_sealing_update(update)?;
        if changed {
            let needs_humidity = self.hvac.dynamic_ducts_active();
            self.hvac
                .rebuild_thermal_ports(&mut self.ports, needs_humidity);
        }
        Ok(changed)
    }

    fn compressor_pair_id(&self) -> Option<&str> {
        self.compressor_pair_id.as_deref()
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        Some(self.hvac.config.design_airflow_m3_s)
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.hvac.config.design_airflow_m3_s = airflow_m3_s;
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        Some(self.hvac.shared_airflow_info())
    }

    fn crankcase_threshold_c(&self) -> Option<f64> {
        (self.crankcase_rated_w > 0.0).then_some(self.crankcase_threshold_c)
    }

    fn set_companion_compressor_rtf(&mut self, rtf: f64) {
        self.companion_compressor_rtf = if rtf.is_finite() {
            rtf.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    fn hvac_sequence_rank(&self) -> Option<u32> {
        self.hvac.hvac_sequence_rank()
    }

    fn hvac_is_backup(&self) -> bool {
        self.hvac.hvac_is_backup()
    }

    fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.hvac.set_sequential_allocation_mode(enabled);
    }

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.hvac.set_duct_step_context(ctx);
    }

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.hvac.reset_stochastic_state();
        // The step-local ER lockout eligibility resolves again on the next
        // prepared or committed control pass.
        self.step_er_allowed_by_lockout = false;
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        self.hvac.schedule_column_indices()
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        Ok(self.hvac.remap_schedule_columns(remaps))
    }

    fn checkpoint_version() -> u32 {
        HEATER_CHECKPOINT_VERSION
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

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.init(config, env)
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.prepare_control(env)
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.update_control(env)
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.step(env, dt, ports)
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        Some(self.hvac.thermostat_fsm.thermostat.band_class)
    }

    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        Some(hares_types::ThermostatAxes::One(
            hares_types::ThermostatAxis::Heating,
        ))
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        Some(self.hvac.thermostat_fsm.setpoint_state(
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating),
            DrSetpoint::on_effective_tier(
                hares_types::ThermostatAxis::Heating,
                self.dr_setpoint_offset_c,
            ),
        ))
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        // Primary component: the heat-pump compressor (class default pf 0.84,
        // or a user "zip" override). Fan/loop-pump component ZIPs are
        // secondary; ER backup/defrost elements are resistive (Q ≡ 0).
        Some(self.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn aux_strip_power_and_rating_w(&self) -> Option<(f64, f64)> {
        // Only an electric strip heater reports: fuel-fired backup is not a
        // strip, and a unit with no electric backup capacity has no strip.
        if self.backup_fuel_type.is_some() {
            return None;
        }
        let rated_electric_w = self.backup_capacity_w * self.backup_eir;
        if rated_electric_w <= 0.0 || rated_electric_w.is_nan() {
            return None;
        }
        Some((self.last_backup_er_w.unwrap_or(f64::NAN), rated_electric_w))
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        self.save_state()
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::Heater {
                force_ideal_capacity: self.hvac.force_ideal_capacity,
                last_backup_er_w: self.last_backup_er_w,
            },
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "HeatPumpHeater", self.descriptor.id, |snap| {
            let (force_ideal_capacity, last_backup_er_w) =
                snap.extra_heater("HeatPumpHeater", self.descriptor.id)?;
            self.load_state(&snap.checkpoint)?;
            self.hvac.force_ideal_capacity = force_ideal_capacity;
            self.last_backup_er_w = last_backup_er_w;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        self.load_state(state)
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        self.apply_control_unchecked(signal)
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "rated_capacity_w",
                self.hvac
                    .config
                    .heating_capacities_w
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
                "backup_capacity_w",
                self.backup_capacity_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "backup_eir",
                self.backup_eir,
                hares_types::Unit::Dimensionless,
            ),
        ]
    }

    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        EquipmentHealthCounts {
            curve_index_clamps: self.hvac.take_biquadratic_clamp_count(),
            cross_tier_deadband_events: self.hvac.take_cross_tier_deadband_count(),
            ..Default::default()
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        self.hvac.take_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::super::continuity::capture(
            &self.hvac.thermostat_fsm,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating),
        ))
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        super::super::continuity::apply_and_publish(
            super::super::continuity::ContinuityOwner::HvacEquipment(&mut self.hvac),
            state,
            &self.descriptor,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating),
            &mut self.core_output,
            &mut self.telemetry,
            |fsm, _| {
                self.operating_mode = OperatingMode::Off;
                self.run_time_s = 0.0;
                self.cycle_on_steps = 0;
                self.cycle_off_steps = 0;
                self.defrost_active = false;
                self.defrost_time_fraction = 0.0;
                self.defrost_accumulator_s = 0.0;
                self.defrost_cycle_tracker = DefrostCycleTracker::new();
                self.pan_heater_on = false;
                self.last_er_off_at = None;
                self.er_was_on = false;
                self.prev_base_setpoint = fsm.effective_setpoints().heating_c;
                self.er_lockout_remaining_s = 0.0;
                self.prev_zone_temp_c = f64::NAN;
                self.er_soft_lockout = false;
                self.soft_lockout_elapsed_s = 0.0;
                self.step_er_allowed_by_lockout = false;
                self.last_backup_er_w = None;
                self.crankcase_heater_w = 0.0;
                self.companion_compressor_rtf = 0.0;
                self.ideal_capacity_w = 0.0;
                self.ideal_capacity_signal_arrived = false;
                self.ctrl_load_fraction = 1.0;
                self.ctrl_duty_cycle = 1.0;
                self.ctrl_power_limit_w = f64::INFINITY;
                self.ctrl_mode_override = None;
                self.dr_setpoint_offset_c = 0.0;
                self.dr_load_fraction = 1.0;
                self.dr_duty_cycle = 1.0;
                self.dr_duration_remaining_s = None;
                self.dr_level = DRLevel::Normal;
                self.last_nominal_draw_w = None;
                fsm.effective_setpoints().heating_c
            },
        )
    }
}

delegate_equipment!(ASHPHeater, core, HeatPumpHeaterCore);
delegate_equipment!(MinisplitHeater, core, HeatPumpHeaterCore);
delegate_equipment!(GshpHeater, core, HeatPumpHeaterCore);
delegate_equipment!(WshpHeater, core, HeatPumpHeaterCore);

impl HeatPumpHeaterCore {
    fn new(config: EquipmentConfig, variant: HeaterVariant) -> Self {
        let zone = constructor_zone_id(&config);
        let equipment_type = match variant {
            HeaterVariant::Ashp => "ASHP Heater",
            HeaterVariant::Minisplit => "MSHP Heater",
            HeaterVariant::Gshp => "GSHP Heater",
            HeaterVariant::Wshp => "WSHP Heater",
        };
        let default_backup = match variant {
            HeaterVariant::Ashp => DEFAULT_BACKUP_CAPACITY_W,
            HeaterVariant::Minisplit => 0.0,
            HeaterVariant::Gshp => 0.0,
            HeaterVariant::Wshp => 0.0,
        };
        let backup_capacity_w = config
            .typed::<HeatPumpHeaterConfig>()
            .ok()
            .and_then(|cfg| cfg.common.backup_capacity_w)
            .unwrap_or_else(|| {
                if default_backup > 0.0 {
                    tracing::warn!(
                        "HeatPumpHeater backup_capacity_w not specified; \
                         falling back to default {default_backup} W"
                    );
                }
                default_backup
            })
            .max(0.0);
        let hvac_type = match variant {
            HeaterVariant::Ashp => {
                if backup_capacity_w > 0.0 {
                    HvacEquipmentType::AshpHeatPumpAux
                } else {
                    HvacEquipmentType::AshpHeatPumpOnly
                }
            }
            HeaterVariant::Minisplit => HvacEquipmentType::MiniSplitHeat,
            HeaterVariant::Gshp => HvacEquipmentType::GshpHeatPumpHeating,
            HeaterVariant::Wshp => HvacEquipmentType::WshpHeatPumpHeating,
        };

        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::HVAC_HEATING,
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
                telemetry_fields: heater_telemetry_fields(),
                zone_type: None,
            },
            ports: served_zone_ports(&[PortDeclaration::electrical()], zone, false),
            telemetry: default_heater_telemetry(),
            core_output: CoreOutput::default(),
            hvac: HvacEquipment::new(hvac_type, zone),
            operating_mode: OperatingMode::Off,
            source_temp: match variant {
                HeaterVariant::Gshp => SourceTemperature::BoreholeGFunction {
                    model: std::sync::Arc::new(
                        hares_physics::borehole::BoreholeGFunctionModel::new(
                            hares_physics::borehole::BoreholeConfig::default(),
                        ),
                    ),
                },
                HeaterVariant::Wshp => SourceTemperature::Constant(10.0),
                _ => SourceTemperature::OutdoorAir,
            },
            defrost_config: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                DefrostConfig {
                    control: DefrostControl::Disabled,
                    ..DefrostConfig::on_demand(1.0, 0.0)
                }
            } else {
                DefrostConfig::on_demand(1.0, 0.0)
            },
            hp_lockout_temp_c: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                // Why: sentinel — no realistic climate reaches -100°C outdoor
                // air temperature. GSHP/WSHP heat-pump lockout is based on
                // entering water/ground temperature (not outdoor air), so the
                // outdoor-air lockout is never triggered for these variants.
                // Matches the `100.0` "always allowed" convention for ER
                // lockout elsewhere in this file.
                -100.0
            } else {
                DEFAULT_HP_LOCKOUT_TEMP_C
            },
            hp_lockout_hysteresis_c: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp)
            {
                0.0
            } else {
                DEFAULT_HP_LOCKOUT_HYSTERESIS_C
            },
            hp_available: false,
            er_lockout_temp_c: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                // Why: sentinel — no realistic climate reaches 100°C outdoor
                // air temperature. GSHP/WSHP ER backup-lockout is based on
                // entering water/ground temperature (not outdoor air), so the
                // outdoor-air-driven lockout is never active for these
                // variants. Matches the `-100.0` "never limited" convention
                // for the HP lockout sentinel above.
                100.0
            } else {
                DEFAULT_ER_LOCKOUT_TEMP_C
            },
            max_oat_supplemental_c: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp)
            {
                f64::INFINITY
            } else {
                MAX_OAT_SUPPLEMENTAL_C
            },
            er_setpoint_offset_c: 0.0,
            min_er_cycle_time_s: DEFAULT_MIN_ER_CYCLE_TIME_S,
            backup_capacity_w,
            backup_eir: DEFAULT_BACKUP_EIR,
            backup_fuel_type: None,
            er_stages: 1,
            er_stage_capacity_w: backup_capacity_w,
            pan_heater_w: 0.0,
            pan_heater_temp_c: MSHP_PAN_HEATER_DEFAULT_TEMP_C,
            pan_heater_on: false,
            variant,
            run_time_s: 0.0,
            cycle_on_steps: 0,
            cycle_off_steps: 0,
            defrost_active: false,
            defrost_time_fraction: 0.0,
            defrost_accumulator_s: 0.0,
            defrost_cycle_tracker: DefrostCycleTracker::new(),
            last_er_off_at: None,
            er_was_on: false,
            prev_base_setpoint: f64::NEG_INFINITY,
            er_lockout_remaining_s: 0.0,
            er_hard_lockout_time_s: DEFAULT_ER_HARD_LOCKOUT_TIME_S,
            er_soft_lockout_time_s: DEFAULT_ER_HARD_LOCKOUT_TIME_S,
            prev_zone_temp_c: f64::NAN,
            er_soft_lockout: false,
            soft_lockout_elapsed_s: 0.0,
            step_er_allowed_by_lockout: false,
            heating_shr: 1.0,
            pump_loop_depth_m: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                60.0
            } else {
                0.0
            },
            pump_pipe_diameter_m: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                0.025
            } else {
                0.0
            },
            pump_flow_rate_m3_per_s: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp)
            {
                0.00019
            } else {
                0.0
            },
            pump_efficiency: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                0.35
            } else {
                0.0
            },
            pump_motor_efficiency: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                0.40
            } else {
                0.0
            },
            pump_system_head_loss_m: if matches!(variant, HeaterVariant::Gshp | HeaterVariant::Wshp)
            {
                3.0
            } else {
                0.0
            },
            use_ideal: false,
            ideal_capacity_w: 0.0,
            ideal_capacity_signal_arrived: false,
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
            pump_zip: hares_physics::zip::ZipLoad::constant_power(),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            fan_zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            pump_zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            last_nominal_draw_w: None,
            last_backup_er_w: None,
            crankcase_rated_w: 0.0,
            crankcase_threshold_c: f64::NEG_INFINITY,
            crankcase_capacity_curve: None,
            crankcase_heater_w: 0.0,
            companion_compressor_rtf: 0.0,
            compressor_pair_id: None,
            telemetry_caches: HeaterTelemetryCaches::default(),
        }
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.hvac.init(config, env)?;
        if config.raw_data().is_some() {
            self.hvac.config.duct_zone_id =
                super::super::helpers::parse_zone_id_key(config, "duct_zone_id")?;
        }
        self.telemetry = default_heater_telemetry();
        register_ebm_telemetry_keys(&mut self.telemetry);
        self.init_from_typed(config, env)?;

        self.operating_mode = OperatingMode::Off;
        self.defrost_active = false;
        self.defrost_time_fraction = 0.0;
        self.defrost_accumulator_s = 0.0;
        self.defrost_cycle_tracker = DefrostCycleTracker::new();
        self.pan_heater_on = false;
        self.last_er_off_at = None;
        self.er_was_on = false;
        self.prev_base_setpoint = self.hvac.effective_setpoints().heating_c;
        self.er_lockout_remaining_s = 0.0;
        self.prev_zone_temp_c = f64::NAN;
        self.er_soft_lockout = false;
        self.soft_lockout_elapsed_s = 0.0;
        self.step_er_allowed_by_lockout = false;
        self.last_backup_er_w = None;
        self.crankcase_heater_w = 0.0;
        self.companion_compressor_rtf = 0.0;
        self.hp_available = env.weather.outdoor_temp_c >= self.hp_lockout_temp_c;
        self.run_time_s = 0.0;
        self.cycle_on_steps = 0;
        self.cycle_off_steps = 0;
        self.ctrl_duty_cycle = 1.0;
        self.ctrl_power_limit_w = f64::INFINITY;
        self.ctrl_mode_override = None;
        self.hvac.clear_control_preparation();
        self.ctrl_load_fraction = 1.0;
        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duty_cycle = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        // The secondary fan and (GSHP/WSHP only) circulation pump reactive
        // rows take the `secondary_pf` overrides (only `pf` changes); their
        // real responses keep evaluating the physical component rows.
        let secondary_pf = config
            .require_typed::<HeatPumpHeaterConfig>("Heat Pump Heater")?
            .common
            .secondary_pf;
        self.fan_zip = crate::hvac::reactive::secondary_motor_zip(
            &self.zip,
            crate::hvac::reactive::secondary_motor_zip_with_pf(
                crate::hvac::reactive::FAN_MOTOR_ZIP,
                secondary_pf.and_then(|pf| pf.fan),
            ),
        );
        self.pump_zip = crate::hvac::reactive::secondary_motor_zip(
            &self.zip,
            crate::hvac::reactive::secondary_motor_zip_with_pf(
                crate::hvac::reactive::LOOP_PUMP_ZIP,
                secondary_pf.and_then(|pf| pf.pump),
            ),
        );
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.fan_zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.fan_zip.pf);
        self.pump_zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.pump_zip.pf);
        self.telemetry.set(
            tk::BIQUADRATIC_CURVE_SOURCE,
            self.hvac.config.biquadratic_curve_source.telemetry_value(),
        );
        self.core_output = CoreOutput::default();

        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn init_from_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        let cfg = config.require_typed::<HeatPumpHeaterConfig>("Heat Pump Heater")?;
        cfg.validate()?;
        // Narrow both retention encodings (`HeatingCapacityRetention` and
        // `capacity_ratio_at_17f`) once at the boundary. A ground- or
        // water-source unit's capacity follows its source-loop temperature,
        // not outdoor air, so either outdoor-air retention form fails closed.
        let retention = cfg.capacity_retention()?;
        if matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp) && retention.is_some()
        {
            return Err(HaresError::Equipment(format!(
                "{}: heating capacity retention (heating_capacity_retention_fraction/temp_c \
                 or capacity_ratio_at_17f) is not applicable; a ground- or water-source \
                 heat pump's capacity follows its source loop temperature, not outdoor air",
                config.name
            )));
        }
        // Ground- and water-source heat pumps have no crankcase heater: a
        // positive configured draw fails closed rather than being silently
        // discarded.
        if matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp)
            && let Some(w) = cfg.crankcase_heater_w
            && w > 0.0
        {
            return Err(HaresError::Equipment(format!(
                "{}: crankcase_heater_w={w} is not applicable; a ground- or water-source \
                 heat pump has no crankcase heater",
                config.name
            )));
        }
        let is_mini_split =
            cfg.common.is_mini_split || matches!(self.variant, HeaterVariant::Minisplit);
        let (default_crankcase_w, default_crankcase_threshold_c) =
            match (self.variant, is_mini_split) {
                (HeaterVariant::Gshp | HeaterVariant::Wshp, _) => (0.0, f64::NEG_INFINITY),
                (HeaterVariant::Minisplit, _) | (HeaterVariant::Ashp, true) => (
                    DEFAULT_MSHP_CRANKCASE_HEATER_W,
                    MSHP_CRANKCASE_HEATER_THRESHOLD_C,
                ),
                (HeaterVariant::Ashp, false) => (
                    DEFAULT_CRANKCASE_HEATER_W,
                    ASHP_CRANKCASE_HEATER_THRESHOLD_C,
                ),
            };
        self.crankcase_rated_w =
            if matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                0.0
            } else {
                cfg.crankcase_heater_w.unwrap_or(default_crankcase_w)
            };
        self.crankcase_threshold_c =
            if matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                f64::NEG_INFINITY
            } else {
                cfg.crankcase_heater_threshold_c
                    .unwrap_or(default_crankcase_threshold_c)
            };
        self.crankcase_capacity_curve =
            if matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
                None
            } else {
                cfg.crankcase_capacity_curve_coeffs
            };
        self.compressor_pair_id = cfg.common.compressor_pair_id.clone();
        // The `pump` override applies only to ground- and water-source units;
        // an air-source or mini-split heat pump has no circulation pump.
        if let Some(pf) = &cfg.common.secondary_pf
            && pf.pump.is_some()
            && !matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp)
        {
            return Err(HaresError::Equipment(format!(
                "{}: secondary_pf.pump is not applicable; an air-source or mini-split \
                 heat pump has no circulation pump",
                config.name
            )));
        }

        // The GSHP's ground model takes the borehole geometry the typed
        // config declares; the shared mapping also feeds its validation.
        if matches!(self.variant, HeaterVariant::Gshp) {
            self.source_temp = SourceTemperature::BoreholeGFunction {
                model: std::sync::Arc::new(hares_physics::borehole::BoreholeGFunctionModel::new(
                    cfg.common.borehole_config(),
                )),
            };
        }

        self.hvac.config.heating_capacities_w =
            if let Some(stages) = &cfg.common.stage_heating_capacities_w {
                if stages.is_empty() {
                    // An empty table is not a valid stage table: at one
                    // speed (or a mini-split) no config-level length
                    // check runs, and a zero-stage unit would pass every
                    // later check and evaluate no stage at all.
                    return Err(HaresError::Equipment(
                        "Heat pump heater init: stage_heating_capacities_w is empty; \
                         an empty table is not a valid stage table"
                            .into(),
                    ));
                }
                stages.clone()
            } else if let Some(cap) = cfg.common.heating_capacity_w {
                vec![cap]
            } else {
                return Err(HaresError::Equipment(
                    "heating_capacity_w required for HeatPumpHeater; \
                     capacity must be provided in HPXML or computed by autosizing"
                        .into(),
                ));
            };

        if !is_mini_split {
            let n_speeds = cfg.effective_number_of_speeds() as usize;
            if n_speeds >= 2 && self.hvac.config.heating_capacities_w.len() < n_speeds {
                return Err(hares_types::HaresError::Equipment(format!(
                    "Heat pump heater init: number_of_speeds={n_speeds} but only {} heating capacity value(s) provided; supply stage_heating_capacities_w with {} elements",
                    self.hvac.config.heating_capacities_w.len(),
                    n_speeds,
                )));
            }
        }

        let default_eir = cfg.common.heating_eir.unwrap_or(DEFAULT_HEATING_EIR);
        self.hvac.config.eir_by_stage = if let Some(stages) = &cfg.common.stage_heating_eirs {
            if stages.is_empty() {
                // An empty table is not a valid stage table: on a
                // single-capacity mini-split the stage expansion below
                // indexes the base EIR at position 0 and would panic
                // here before any length check could speak.
                return Err(HaresError::Equipment(
                    "Heat pump heater init: stage_heating_eirs is empty; \
                     an empty table is not a valid stage table"
                        .into(),
                ));
            }
            stages.clone()
        } else {
            // No explicit EIR table: the default EIR fills every stage the
            // capacity table carries (the furnace's own convention), so a
            // multi-speed unit without an EIR table evaluates the same
            // EIR at every stage.
            let stage_count = self.hvac.config.heating_capacities_w.len();
            vec![default_eir; stage_count]
        };

        if let Some(r) = cfg.common.charge_defect_ratio {
            super::super::hvac_core::apply_charge_defect_correction(
                &mut self.hvac.config.heating_capacities_w,
                &mut self.hvac.config.eir_by_stage,
                r,
            );
        }

        if is_mini_split {
            // The declared control mode wins: a single- or two-stage mini-split
            // runs its declared ladder, and a mini-split whose mode fixes no
            // stage count (variable-speed, multi-speed, or unstated) expands a
            // bare rated capacity to the four-stage default table. A declared
            // two-stage mode with only a rated capacity present (a degraded
            // resolution that attached no stage table) still expands to a
            // two-stage fallback ladder, so the built ladder matches the
            // declared stage count rather than leaving one stage under a
            // two-speed control mode.
            let speed_mode = cfg
                .common
                .speed_control_mode
                .unwrap_or(SpeedControlMode::VariableSpeedIdeal);
            self.hvac.config.speed_control_mode = speed_mode;
            let declared_stages = speed_mode.declared_stage_count().map_or(4, usize::from);
            if declared_stages > 1 && self.hvac.config.heating_capacities_w.len() == 1 {
                let base_cap = self.hvac.config.heating_capacities_w[0];
                let base_eir = self.hvac.config.eir_by_stage[0];
                // The default stage table is OCHRE's `MSHP Heater` row
                // (MSHP_DEFAULT_STAGE_RATIOS): the top stage exceeds rated and
                // the CSV's per-stage COP columns are adopted at the resolve
                // layer for HPXML inputs. A two-stage declaration takes the
                // table's endpoint pair, the same `[0.4, 1.2]` the resolver's
                // `4 -> 2` downsampling selects. EnergyPlus's
                // Coil:Heating:DX:MultiSpeed takes explicit stage capacities and
                // has no spacing default. A declared min_compressor_fraction
                // (HPXML MinimumCapacity), including exactly 0.25, keeps the even
                // family from that fraction as the explicit override; undeclared
                // takes OCHRE's table. The inspection surface reads this same
                // shared ladder.
                let ratios = mini_split_fallback_capacity_ratios(
                    true,
                    speed_mode.declared_stage_count(),
                    cfg.common.min_compressor_fraction,
                );
                let n = ratios.len();
                self.hvac.config.heating_capacities_w =
                    ratios.iter().map(|r| base_cap * r).collect();
                if cfg.common.stage_heating_eirs.is_none() {
                    let benefit = cfg.common.eir_part_load_benefit.unwrap_or(0.0);
                    let top_ratio = ratios[ratios.len() - 1];
                    // eir[i] = rated_eir * (1 - benefit * (1 - frac[i])), with
                    // frac[i] the stage's fraction of the top stage.
                    // benefit=0 yields constant EIR. Inverter compressors
                    // typically see 10-20% COP improvement at minimum speed due
                    // to reduced pressure ratio (AHRI 210/240 variable-speed
                    // test procedure).
                    self.hvac.config.eir_by_stage = ratios
                        .iter()
                        .map(|r| base_eir * (1.0 - benefit * (1.0 - r / top_ratio)))
                        .collect();
                }
                tracing::debug!(
                    n_stages = n,
                    top_ratio = ratios[ratios.len() - 1],
                    "MSHP stage table from default ratios or the declared minimum fraction"
                );
            }
            self.hvac.config.duct_dse = 1.0;
            // The pan heater's rated draw is an OCHRE class attribute in kW
            // (HVAC.py:1482); this field joins the watt-valued electric sum,
            // so the conversion lands once, where the unit changes.
            self.pan_heater_w = MSHP_PAN_HEATER_DEFAULT_KW * KW_TO_W;
        } else {
            self.hvac.config.speed_control_mode =
                cfg.common
                    .speed_control_mode
                    .unwrap_or(match cfg.common.number_of_speeds {
                        0 | 1 => SpeedControlMode::SingleSpeed,
                        2 => SpeedControlMode::TwoSpeedTime,
                        _ => SpeedControlMode::MultiSpeedInterpolated,
                    });
        }
        self.hvac.config.duct_zone_id = cfg.common.duct.duct_zone_id.map(hares_types::ZoneId);

        // Shared init resolves Cd before this equipment selects its final
        // speed mode. Re-resolve for the final speed mode now so the no-curve
        // PLF fallback uses the matching coefficient; explicit Cd overrides
        // still win.
        self.hvac.runtime.plf_cooling_degradation_coeff = cfg.common.plf_cd.unwrap_or_else(|| {
            super::super::core_config::resolve_cd(
                config,
                self.hvac.config.speed_control_mode,
                super::super::core_config::extract_numeric(config, "rated_seer"),
                super::super::core_config::extract_numeric(config, "rated_hspf"),
                super::super::staging::DEFAULT_PLF_DEGRADATION_COEFF,
            )
        });

        // The furnace's stage-count contract: the EIR table and the
        // capacity table describe the same stages. A user EIR table
        // shorter than the stage list silently reused its last EIR for
        // every stage past the table's end (and a longer one's extra
        // rows were never read), so the mismatch fails construction
        // naming the two counts. Runs after the stage expansion above:
        // both tables are in their final shape here.
        if self.hvac.config.heating_capacities_w.len() != self.hvac.config.eir_by_stage.len() {
            return Err(hares_types::HaresError::Equipment(format!(
                "Heat pump heater init: stage_heating_eirs has {} element(s) but the heating \
                 stage table has {} stage(s); supply one EIR per stage or none",
                self.hvac.config.eir_by_stage.len(),
                self.hvac.config.heating_capacities_w.len(),
            )));
        }

        // Fan-specific power is normalized to the primary-stage maximum
        // airflow, sized after the stage table above is final: OCHRE's fan
        // power per unit flow divides by `rated_flow_rate =
        // max(flow_rate_list)` with the flow rates derived from the per-stage
        // capacities (HVAC.py:126-150), so the reference's declared fan power
        // ("Rated Auxiliary Power (W)", fed by HPXML FanPowerWatts) is the
        // max-stage fan power. Sizing before the stage expansion would overdraw
        // the 1.2 top stage by 20%.
        let own_max_capacity_w = self
            .hvac
            .config
            .heating_capacities_w
            .iter()
            .copied()
            .reduce(f64::max)
            .unwrap_or_else(|| {
                tracing::warn!(
                    "HeatPumpHeater fan-power sizing: heating_capacities_w is empty; \
                     falling back to DEFAULT_HEATING_CAPACITY_W = {DEFAULT_HEATING_CAPACITY_W} W"
                );
                DEFAULT_HEATING_CAPACITY_W
            });
        let own_max_airflow_m3_s = self.hvac.config.airflow_m3_s_per_w * own_max_capacity_w;
        if let Some(fan_power_w) = cfg.common.fan_power_w {
            self.hvac.config.fan_power_w_per_m3_s = if own_max_airflow_m3_s > 0.0 {
                fan_power_w.max(0.0) / own_max_airflow_m3_s
            } else {
                0.0
            };
        }
        self.hvac.config.configured_design_airflow_m3_s = cfg.common.design_airflow_m3_s;
        self.hvac.config.own_max_airflow_m3_s = own_max_airflow_m3_s;
        self.hvac.config.design_airflow_m3_s =
            super::super::core_config::resolve_design_airflow_m3_s(
                config.name.as_str(),
                cfg.common.design_airflow_m3_s,
                own_max_airflow_m3_s,
            )?;

        if is_mini_split {
            self.hvac.config.duct_dse = 1.0;
            self.hvac.update_zone_heat_fractions()?;
            self.hvac.rebuild_thermal_ports(&mut self.ports, false);
        } else {
            let rated_cap = own_max_capacity_w;
            let fan_flow = own_max_airflow_m3_s;
            let n_speeds = self.hvac.config.heating_capacities_w.len().min(255) as u8;
            let cap_low = (n_speeds > 1)
                .then(|| self.hvac.config.heating_capacities_w.first().copied())
                .flatten();
            let flow_low = cap_low.map(|c| self.hvac.config.airflow_m3_s_per_w * c);
            self.hvac.init_duct_distribution(
                &cfg.common.duct,
                &DuctDistributionInputs {
                    season: DuctSeason::Heating,
                    capacity_w: rated_cap,
                    fan_flow_m3_s: fan_flow,
                    n_speeds,
                    capacity_low_w: cap_low,
                    fan_flow_low_m3_s: flow_low,
                    is_heat_pump: true,
                },
            )?;
            let needs_humidity = self.hvac.dynamic_ducts_active();
            self.hvac
                .rebuild_thermal_ports(&mut self.ports, needs_humidity);
        }
        self.descriptor.zone = self.hvac.config.zone_id;

        // Backup heating from typed config. An active ASHP heating axis
        // requires backup capacity, either explicit in HPXML or computed by
        // autosizing from the design heating load. A cooling-only unit keeps
        // an inactive heater spec, but that spec needs no backup. MSHP and
        // source-loop backup are optional and default to 0.0 W.
        self.backup_capacity_w = if let Some(cap) = cfg.common.backup_capacity_w {
            cap.max(0.0)
        } else {
            match self.variant {
                HeaterVariant::Ashp
                    if cfg.common.fraction_heating_load_served.unwrap_or(1.0) > 0.0 =>
                {
                    return Err(HaresError::Equipment(
                        "backup_capacity_w required for ASHP Heater; \
                         backup capacity must be provided in HPXML or computed by autosizing"
                            .into(),
                    ));
                }
                HeaterVariant::Ashp
                | HeaterVariant::Minisplit
                | HeaterVariant::Gshp
                | HeaterVariant::Wshp => 0.0,
            }
        };
        self.backup_eir = cfg
            .common
            .backup_eir
            .unwrap_or_else(|| eir_from_backup_fuel(cfg.common.backup_fuel))
            .max(0.0);
        self.backup_fuel_type = fuel_type_from_backup_fuel(cfg.common.backup_fuel);
        // A combustion backup (dual-fuel heat pump) burns fuel while the
        // burner runs and the step publishes that flow in `flows.fuel_w`;
        // the FUEL capability is declared exactly when the flow can appear,
        // so the contract holds in both directions. It follows the config
        // init applies, which is the override-merged one at assembly.
        self.descriptor
            .core_capabilities
            .set(CoreCapabilities::FUEL, self.backup_fuel_type.is_some());
        self.er_stages = cfg.common.er_stages;
        self.er_stage_capacity_w = if self.er_stages > 0 && self.backup_capacity_w > 0.0 {
            self.backup_capacity_w / self.er_stages as f64
        } else {
            0.0
        };
        if !matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
            self.hp_lockout_temp_c = cfg.hp_lockout_temp_c.unwrap_or(DEFAULT_HP_LOCKOUT_TEMP_C);
            self.hp_lockout_hysteresis_c = DEFAULT_HP_LOCKOUT_HYSTERESIS_C;
            self.er_lockout_temp_c = cfg.er_lockout_temp_c.unwrap_or(DEFAULT_ER_LOCKOUT_TEMP_C);
            self.max_oat_supplemental_c = cfg
                .max_oat_supplemental_c
                .unwrap_or(MAX_OAT_SUPPLEMENTAL_C)
                .min(MAX_OAT_SUPPLEMENTAL_C);
        } else {
            if let Some(v) = cfg.hp_lockout_temp_c {
                self.hp_lockout_temp_c = v;
            }
            self.hp_lockout_hysteresis_c = 0.0;
            if let Some(v) = cfg.er_lockout_temp_c {
                self.er_lockout_temp_c = v;
            }
            if let Some(v) = cfg.max_oat_supplemental_c {
                self.max_oat_supplemental_c = v.min(MAX_OAT_SUPPLEMENTAL_C);
            }
        }
        self.er_setpoint_offset_c = cfg.er_setpoint_offset_c.unwrap_or(
            self.hvac.thermostat_fsm.thermostat.hysteresis_c
                * (DEFAULT_ER_SETPOINT_OFFSET_MULTIPLIER - DEFAULT_ER_SETPOINT_DEADBAND_OFFSET),
        );
        self.er_hard_lockout_time_s = cfg
            .er_hard_lockout_time_s
            .unwrap_or(DEFAULT_ER_HARD_LOCKOUT_TIME_S);
        // OCHRE HVAC.py:1214-1223: the soft lockout defaults to the hard
        // lockout's own value, and a soft time below the hard one warns
        // and clamps up to the hard value - the soft stage extends the
        // hard lockout, never shortens it.
        self.er_soft_lockout_time_s = match cfg.er_soft_lockout_time_s {
            Some(soft) if soft < self.er_hard_lockout_time_s => {
                tracing::warn!(
                    er_hard_lockout_time_s = self.er_hard_lockout_time_s,
                    er_soft_lockout_time_s = soft,
                    "ER soft lockout time is below the hard lockout time; \
                     clamping the soft lockout up to the hard value"
                );
                self.er_hard_lockout_time_s
            }
            Some(soft) => soft,
            None => self.er_hard_lockout_time_s,
        };

        if matches!(self.variant, HeaterVariant::Ashp) {
            self.hvac.config.equipment_type = if self.backup_capacity_w > 0.0 {
                HvacEquipmentType::AshpHeatPumpAux
            } else {
                HvacEquipmentType::AshpHeatPumpOnly
            };
            self.hvac.config.supply_air_temp_c = self
                .hvac
                .config
                .equipment_type
                .default_supply_air_temp_c(env.weather.outdoor_temp_c);
        }

        self.telemetry
            .set(tk::HP_LOCKOUT_TEMP_C, self.hp_lockout_temp_c);
        self.telemetry
            .set(tk::ER_LOCKOUT_TEMP_C, self.er_lockout_temp_c);
        self.telemetry
            .set(tk::ER_SETPOINT_OFFSET_C, self.er_setpoint_offset_c);
        self.telemetry
            .set(tk::ER_HARD_LOCKOUT_TIME_S, self.er_hard_lockout_time_s);
        self.telemetry
            .set(tk::ER_SOFT_LOCKOUT_TIME_S, self.er_soft_lockout_time_s);
        self.telemetry
            .set(tk::BACKUP_CAPACITY_W, self.backup_capacity_w);
        self.telemetry.set(tk::BACKUP_EIR, self.backup_eir);
        self.telemetry.set(
            tk::MIN_COMPRESSOR_FRACTION,
            cfg.common
                .min_compressor_fraction
                .unwrap_or(DEFAULT_MIN_COMPRESSOR_FRACTION),
        );

        self.heating_shr = cfg.heating_shr.unwrap_or(1.0);

        if matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp) {
            self.pump_loop_depth_m = cfg
                .common
                .pump_loop_depth_m
                .unwrap_or(self.pump_loop_depth_m);
            self.pump_pipe_diameter_m = cfg
                .common
                .pump_pipe_diameter_m
                .unwrap_or(self.pump_pipe_diameter_m);
            self.pump_flow_rate_m3_per_s = cfg
                .common
                .pump_flow_rate_m3_per_s
                .unwrap_or(self.pump_flow_rate_m3_per_s);
            self.pump_efficiency = cfg.common.pump_efficiency.unwrap_or(self.pump_efficiency);
            self.pump_motor_efficiency = cfg
                .common
                .pump_motor_efficiency
                .unwrap_or(self.pump_motor_efficiency);
            self.pump_system_head_loss_m = cfg
                .common
                .pump_system_head_loss_m
                .unwrap_or(self.pump_system_head_loss_m);
        }

        if matches!(self.variant, HeaterVariant::Wshp)
            && let Some(ewt) = cfg.common.enter_water_temp_c
        {
            self.source_temp = SourceTemperature::Constant(ewt);
        }

        if !matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp)
            || cfg.defrost.control != DefrostControl::OnDemand
        {
            self.defrost_config = cfg.defrost;
        }

        // Re-anchor the heating capacity ladder to the declared retention
        // point through the 47 F-preserving pivot. Both the
        // `HeatingCapacity17F` ratio and the general
        // `HeatingCapacityRetention` fraction/temperature pair narrow to one
        // anchor; a config declaring both, a partial pair, or an out-of-domain
        // value has already failed `cfg.validate()` above. The ladder is
        // pivoted as a whole so its strictly ascending stage ordering survives
        // wherever the ladder delivers positive capacity. EIR curves (odd
        // indices) are left untouched: efficiency versus temperature is
        // independent of the capacity anchor point.
        if let Some(retention) = retention {
            let (x1_min, x1_max) = self.hvac.config.biquadratic_x1_bounds;
            if !(x1_min..=x1_max).contains(&crate::hvac::heat_pump::RATED_INDOOR_TEMP_C) {
                return Err(HaresError::Equipment(format!(
                    "{}: heating capacity retention requires the rated indoor temperature {} C \
                     within biquadratic_x1 bounds [{x1_min}, {x1_max}] C",
                    config.name,
                    crate::hvac::heat_pump::RATED_INDOOR_TEMP_C,
                )));
            }
            let (x2_min, x2_max) = self.hvac.config.biquadratic_x2_bounds;
            if [
                crate::hvac::heat_pump::RATED_OUTDOOR_TEMP_C,
                retention.temp_c,
            ]
            .into_iter()
            .any(|temp_c| !(x2_min..=x2_max).contains(&temp_c))
            {
                return Err(HaresError::Equipment(format!(
                    "{}: heating capacity retention requires the 47 F and declared retention \
                     temperatures within biquadratic_x2 bounds [{x2_min}, {x2_max}] C; \
                     retention temperature is {} C",
                    config.name, retention.temp_c,
                )));
            }

            let mut capacity_curves: Vec<[f64; 6]> = self
                .hvac
                .config
                .biquadratic_coeffs
                .iter()
                .step_by(2)
                .copied()
                .collect();
            if let Some((stage, ratio)) = capacity_curves
                .iter()
                .map(crate::hvac::heat_pump::CapacityRetention::rated_ratio)
                .enumerate()
                .find(|(_, ratio)| !ratio.is_finite() || *ratio <= 0.0)
            {
                return Err(HaresError::Equipment(format!(
                    "{}: heating capacity retention requires a finite, positive rated curve \
                     ratio at every stage; stage {stage} evaluates to {ratio}",
                    config.name,
                )));
            }
            let outcome = retention
                .reanchor_ladder(&mut capacity_curves)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "{}: heating capacity retention requires a non-empty capacity ladder \
                         with a positive maximum-stage rated curve ratio",
                        config.name,
                    ))
                })?;
            let rel_error =
                (outcome.pre_pivot_ratio - retention.fraction).abs() / retention.fraction.max(1e-6);
            if rel_error > 0.10 {
                tracing::warn!(
                    fraction = retention.fraction,
                    curve_ratio = outcome.pre_pivot_ratio,
                    rel_error_pct = rel_error * 100.0,
                    temp_c = retention.temp_c,
                    "heating capacity curve deviates from declared retention; re-anchoring ladder",
                );
            }
            for (stage, curve) in capacity_curves.iter().enumerate() {
                self.hvac.config.biquadratic_coeffs[stage * 2] = *curve;
            }
        }

        let n_speeds = self
            .hvac
            .config
            .heating_capacities_w
            .len()
            .max(self.hvac.config.cooling_capacities_w.len());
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

    /// Resolves the current-step schedule setpoints the solver's pre-dispatch
    /// `ideal_target()` reads, without committing any control state.
    ///
    /// The committing pass ([`Self::update_control`]) runs after actor
    /// dispatch; this preparation pass runs before it. It never advances the
    /// ER lockout clocks, selects a speed stage, or updates HP availability,
    /// so the pair commits each of those exactly once per timestep.
    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.use_ideal = self.hvac.use_ideal_capacity(env);

        // A de-energized bus, an unavailable heating period, a forced mode, or
        // a load shed bypasses thermostat resolution in the committing pass,
        // so preparation has no schedule work to do. The step-local forced-off
        // state (which gates the ideal delivery predicate) refreshes here for
        // the solver's pre-dispatch reads. A configured zero service is part
        // of that state: the declared fraction no longer scales the served
        // surface, so this gate is where the zero-fraction contract lives.
        let bus_id = self.electrical_bus_id();
        self.hvac.control_forced_off = self.hvac.config.space_fraction <= 0.0
            || !env.grid.bus_energized(bus_id)
            || env.unavailable_periods.zeroes_space_heating()
            || self
                .ctrl_mode_override
                .is_some_and(|mode| !self.forced_mode_has_call(mode))
            || self.dr_load_fraction <= 0.0;
        // Default to no ER eligibility; the resolved decision below replaces it
        // for a step that reaches schedule preparation.
        self.step_er_allowed_by_lockout = false;
        if !env.grid.bus_energized(bus_id)
            || env.unavailable_periods.zeroes_space_heating()
            || self.ctrl_mode_override.is_some()
            || self.dr_load_fraction <= 0.0
        {
            return;
        }

        if let Err(err) = self.hvac.prepare_schedule_setpoints(env) {
            self.hvac
                .record_control_error(HaresError::Equipment(format!(
                    "{}: {err}",
                    self.descriptor.name
                )));
        }
        if self.hvac.has_control_error() {
            self.hvac.control_forced_off = true;
            return;
        }
        // Resolve the current step's ER lockout eligibility purely, so the
        // Step 1c preview and the Step 1e delivery predicate read the same
        // decision the committing pass will apply. Advances neither clock nor
        // latch.
        self.step_er_allowed_by_lockout = self.prepared_er_allowed_by_lockout(env);
    }

    /// The current step's ER lockout eligibility resolved from the prepared
    /// schedule and the live zone without advancing either clock or latch.
    /// False when the served zone cannot be read, so an unreadable prepared
    /// step predicts no ER delivery rather than an unlocked one. Pure.
    fn prepared_er_allowed_by_lockout(&self, env: &EnvironmentState) -> bool {
        let Ok(zone_id) = self.hvac.config.served_zone() else {
            return false;
        };
        let Ok(zone) = lookup_zone(env, zone_id) else {
            return false;
        };
        let dt_s = env.time_step_secs().max(0.0);
        let base_setpoint = self.hvac.effective_setpoints().heating_c;
        self.er_lockout_decision(base_setpoint, zone.temperature_c, dt_s)
            .allowed
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        // A failed preparation pass fails this control pass closed: the error
        // stays parked for `step()` to take, and no schedule, ER lockout, or
        // staging state moves.
        if self.hvac.has_control_error() {
            self.hvac.clear_control_preparation();
            self.hvac.runtime.duty_cycle = 0.0;
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }

        self.use_ideal = self.hvac.use_ideal_capacity(env);

        // Grid outage: a de-energized bus removes supply power for the
        // compressor, ER backup elements, and blower — force off before any
        // override handling (WH precedent). The ER off-timer bookkeeping
        // advances exactly as for any forced off, so min-off protection is
        // honoured at restoration. Islanded (battery/generator-backed) homes
        // keep an energized bus and are not affected.
        // See docs/outage-behavior.md.
        let bus_id = self.electrical_bus_id();
        self.hvac.control_forced_off = self.hvac.config.space_fraction <= 0.0
            || !env.grid.bus_energized(bus_id)
            || env.unavailable_periods.zeroes_space_heating()
            || self
                .ctrl_mode_override
                .is_some_and(|mode| !self.forced_mode_has_call(mode))
            || self.dr_load_fraction <= 0.0;
        if outage_forces_off(&mut self.hvac, env, bus_id)
            || unavailable_period_forces_off(&mut self.hvac, env, true, false)
        {
            self.hvac.clear_control_preparation();
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            if self.er_was_on {
                self.last_er_off_at = Some(env.current_time);
            }
            self.er_was_on = false;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }

        // A unit declared to serve none of its axis load stays in `Standby`:
        // it delivers no heat and draws no power, standby elements included.
        // The declared fraction no longer scales the served surface, so this
        // gate is the only place the zero-fraction contract is enforced.
        if self.hvac.config.space_fraction <= 0.0 {
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            self.hvac.runtime.last_speed_index = 0;
            self.hvac.runtime.last_speed_frac = 0.0;
            self.hvac.runtime.duty_cycle = 0.0;
            if self.er_was_on {
                self.last_er_off_at = Some(env.current_time);
            }
            self.er_was_on = false;
            self.operating_mode = OperatingMode::Standby;
            return OperatingMode::Standby;
        }

        // A non-heating override or load shed short-circuits thermostat.
        if self
            .ctrl_mode_override
            .is_some_and(|mode| !self.forced_mode_has_call(mode))
            || self.dr_load_fraction <= 0.0
        {
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            if self.er_was_on {
                self.last_er_off_at = Some(env.current_time);
            }
            self.reset_staging();
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }

        // ModeOverride can also force specific HP modes.
        if let Some(forced_mode) = self.ctrl_mode_override {
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            let control = self.forced_control(forced_mode);
            self.hvac.commit_speed_selection(SpeedSelection {
                speed_index: control.speed_index,
                speed_frac: control.speed_frac,
                part_load_ratio: control.duty_cycle,
            });
            self.hvac.runtime.duty_cycle = control.duty_cycle;
            if self.er_was_on && !control.er_on {
                self.last_er_off_at = Some(env.current_time);
            }
            self.er_was_on = control.er_on;
            self.operating_mode = match (control.hp_on, control.er_on) {
                (true, true) => OperatingMode::HeatingHPAndER,
                (true, false) => OperatingMode::HeatingHP,
                (false, true) => OperatingMode::HeatingER,
                (false, false) => OperatingMode::Off,
            };
            return self.operating_mode;
        }

        // A thermostat control error is recorded for the following step to
        // fail with (the same contract the heating classes follow); the
        // unit runs off this step.
        let control = match self.resolve_control(env) {
            Ok(control) => control,
            Err(err) => {
                self.hvac
                    .record_control_error(HaresError::Equipment(format!(
                        "{}: {err}",
                        self.descriptor.name
                    )));
                self.hvac.control_forced_off = true;
                HeaterControl::off()
            }
        };

        self.hvac.commit_speed_selection(SpeedSelection {
            speed_index: control.speed_index,
            speed_frac: control.speed_frac,
            part_load_ratio: control.duty_cycle,
        });
        self.hvac.runtime.duty_cycle = control.duty_cycle;
        if self.er_was_on && !control.er_on {
            self.last_er_off_at = Some(env.current_time);
        }
        self.er_was_on = control.er_on;

        self.operating_mode = match (control.hp_on, control.er_on) {
            (true, true) => OperatingMode::HeatingHPAndER,
            (true, false) => OperatingMode::HeatingHP,
            (false, true) => OperatingMode::HeatingER,
            (false, false) => OperatingMode::Off,
        };

        self.operating_mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let result = self.step_inner(env, dt, ports);
        // Solver capacity, its arrival flag, and LoadFraction belong to this
        // attempted step only. Clear them on failure too, so a tolerated
        // failure cannot extend a transient curtailment into the next step.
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
        // The strip's delivered power is per-step transient: cleared before
        // the fallible work so a failed step fails closed to a `NaN`
        // numerator, set only when the step commits.
        self.last_backup_er_w = None;
        self.crankcase_heater_w = 0.0;
        if let Some(err) = self.hvac.take_control_error() {
            return Err(err);
        }
        // An arrived zero, wrong-sign, or zero-after-DSE request is an
        // authoritative off step even while the thermostat's heating call
        // remains latched, except that an arrived zero/wrong-sign request
        // never suppresses an active forced heating call. Rest the staging
        // before defrost and cycle bookkeeping so a request that authorizes
        // no heat cannot accumulate frost or advance compressor on-time,
        // on-cycles, speed dwell, or the defrost event clock.
        if self.ideal_request_holds_off()
            && matches!(
                self.operating_mode,
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER | OperatingMode::HeatingER
            )
        {
            if self.er_was_on {
                self.last_er_off_at = Some(env.current_time);
            }
            self.reset_staging();
            self.operating_mode = OperatingMode::Off;
        }
        let ebm_window = step_equivalent_battery(&self.hvac, env)?;
        let dt_s = dt.as_secs_f64();

        let hp_on_control_pre = matches!(
            self.operating_mode,
            OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
        );
        // The inlet wet-bulb is an iterative solve, so compute it at most once
        // per step and only when the defrost model actually reads it. The
        // pre-step FSM check and compute_step share this one value; only their
        // DefrostResults differ, because their capacity and runtime inputs do.
        let inlet_wb_c =
            if hp_on_control_pre && self.defrost_needs_inlet_wb(env.weather.outdoor_temp_c) {
                let zone = lookup_zone(env, self.hvac.config.served_zone()?)?;
                Some(hares_physics::psychrometrics::zone_wet_bulb_c(
                    zone,
                    env.weather.pressure_pa(),
                ))
            } else {
                None
            };

        // The discrete defrost FSM resolves its event only at steps at or
        // below the cycle duration; a longer step cannot, and the continuous
        // model owns the multipliers there, so the pre-step evaluation is
        // skipped entirely.
        let discrete_cycle = self.discrete_defrost_cycle_applies(dt_s);
        // One weather evaluation per committing step: the FSM advance and
        // `compute_step` share this frost state instead of re-running the
        // psychrometric solve. Prepared previews evaluate the same pure function
        // in their own control phase.
        let weather = if hp_on_control_pre {
            self.defrost_weather_eval(env, inlet_wb_c)?
        } else {
            None
        };

        let pre_step_defrost_cycle_tracker = self.defrost_cycle_tracker.clone();
        let pre_step_startup = self.hvac.runtime.startup;
        // Advance the discrete defrost FSM BEFORE compute_step so the current
        // state is visible during step computation. The FSM runs only when
        // the discrete frost cycle is selected and the step can resolve its
        // event (the coarse-dt guard: see `DefrostCycleTracker::resolves_event_at`;
        // a step longer than the event cannot, and the continuous model owns
        // the multipliers there). With the continuous model the tracker stays
        // dormant and evaluate_defrost owns the multipliers.
        if discrete_cycle {
            // Weather still derates the capacity used for backup sizing under
            // curtailment, but frost accumulates only when the compressor can run.
            let (conditions_favor_frost, time_fraction) = weather
                .map(|w| (w.active && self.compressor_delivers(), w.time_fraction))
                .unwrap_or((false, 0.0));
            self.defrost_cycle_tracker.advance(
                dt_s,
                time_fraction,
                conditions_favor_frost,
                env.weather.outdoor_temp_c,
            )?;
        }

        let step_defrost = weather.map(|weather| StepDefrost {
            weather,
            discrete_cycle,
            discrete_defrosting: discrete_cycle && self.defrost_cycle_tracker.is_defrosting(),
        });
        let mut step = self.compute_step(env, dt_s, discrete_cycle, step_defrost)?;
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the compressor, fans, pump, backup heat,
        // and delivered heat run for the energized fraction.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let full_electric_w = step.electric_w;
        let full_standby_w = step.crankcase_w + step.pan_heater_w;
        step.electric_w = availability.served(step.electric_w);
        step.thermal_output_w = availability.served(step.thermal_output_w);
        step.latent_gain_w = availability.served(step.latent_gain_w);
        step.fuel_w = availability.served(step.fuel_w);
        step.compressor_w = availability.served(step.compressor_w);
        step.fan_w = availability.served(step.fan_w);
        step.pump_w = availability.served(step.pump_w);
        step.backup_er_w = availability.served(step.backup_er_w);
        step.pan_heater_w = availability.served(step.pan_heater_w);
        step.hp_capacity_w = availability.served(step.hp_capacity_w);
        step.er_capacity_w = availability.served(step.er_capacity_w);
        step.backup_thermal_w = availability.served(step.backup_thermal_w);
        step.defrost_extra_power_w = availability.served(step.defrost_extra_power_w);
        step.defrost_q_w = availability.served(step.defrost_q_w);
        step.crankcase_w = availability.served(step.crankcase_w);
        self.crankcase_heater_w = step.crankcase_w;

        let dynamic_delivery = self.compute_step_dynamic_delivery(env, &step)?;
        let dynamic_held_off = dynamic_delivery
            .as_ref()
            .is_some_and(|delivery| delivery.held_off);
        // An arrived request or active forced ideal call with no feasible
        // coil, fan, backup, defrost, or loop-pump work is an off step on the
        // static path too. Standby crankcase and pan-heater draw does not make
        // the compressor call active. Restore the speculative defrost/startup
        // advances just as for a dynamic-duct hold-off.
        let ideal_heating_has_no_solution = self.use_ideal
            && (self.ideal_capacity_signal_arrived || self.forced_heating_call_active())
            && matches!(
                self.operating_mode,
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER | OperatingMode::HeatingER
            )
            && !step.defrost_active
            && step.thermal_output_w <= 0.0
            && step.compressor_w <= 0.0
            && step.fan_w <= 0.0
            && step.backup_er_w <= 0.0
            && step.fuel_w <= 0.0
            && step.pump_w <= 0.0;
        let heating_held_off =
            self.ideal_request_holds_off() || dynamic_held_off || ideal_heating_has_no_solution;
        if heating_held_off {
            self.defrost_cycle_tracker = pre_step_defrost_cycle_tracker;
            self.hvac.runtime.startup = pre_step_startup;
            self.hvac
                .apply_startup_capacity_degradation(0.0, dt_s / 60.0, false);
            if self.er_was_on {
                self.last_er_off_at = Some(env.current_time);
            }
            self.reset_staging();
            step.thermal_output_w = 0.0;
            step.on_cycle_sensible_w = 0.0;
            step.latent_gain_w = 0.0;
            step.hp_capacity_w = 0.0;
            step.er_capacity_w = 0.0;
            step.backup_thermal_w = 0.0;
            step.er_stages_on = 0;
            step.defrost_active = false;
            step.defrost_time_fraction = 0.0;
            step.defrost_capacity_multiplier = 1.0;
            step.defrost_q_w = 0.0;
            step.defrost_extra_power_w = 0.0;
            step.fuel_w = 0.0;
            step.compressor_w = 0.0;
            step.fan_w = 0.0;
            step.backup_er_w = 0.0;
            step.pump_w = 0.0;
            step.electric_w = step.crankcase_w + step.pan_heater_w;
            step.nominal_draw_w = if full_standby_w > 0.0 {
                let nominal_w = full_standby_w / self.voltage_response_multipliers(env).2;
                (nominal_w.is_finite() && nominal_w > 0.0).then_some(nominal_w)
            } else {
                None
            };
            self.hvac.runtime.plf_state = 1.0;
            self.operating_mode = OperatingMode::Off;
        }
        let full_electric_w = if heating_held_off {
            full_standby_w
        } else {
            full_electric_w
        };
        let switchover_unserved_w = availability.unserved(full_electric_w);
        // The declared load fraction no longer scales the served extensive
        // thermal, defrost, and borehole surfaces; the sequential allocator
        // sets the control request and the control pass holds a zero fraction
        // in `Standby`.
        let served_thermal_output_w = match &dynamic_delivery {
            Some(delivery) => delivery.served_sensible_w + delivery.served_latent_w,
            None => step.thermal_output_w,
        };
        let served_latent_gain_w = match &dynamic_delivery {
            Some(delivery) => delivery.served_latent_w,
            None => step.latent_gain_w,
        };
        let served_hp_capacity_w = step.hp_capacity_w;
        let served_er_capacity_w = step.er_capacity_w;
        let served_defrost_q_w = step.defrost_q_w;
        let served_defrost_extra_power_w = step.defrost_extra_power_w;
        if let Some(ref delivery) = dynamic_delivery {
            if !delivery.held_off
                && (delivery.served_sensible_w != 0.0
                    || delivery.served_latent_w != 0.0
                    || delivery.duct_zone_sensible_w != 0.0
                    || delivery.duct_zone_latent_w != 0.0)
            {
                self.hvac.write_dynamic_duct_contributions(
                    ports,
                    delivery,
                    ThermalCategory::HvacHeating,
                )?;
            }
        } else if served_thermal_output_w > 0.0 {
            let sensible_gain_w = served_thermal_output_w - served_latent_gain_w;
            self.hvac.write_zone_thermal_contributions(
                ports,
                sensible_gain_w,
                served_latent_gain_w,
                ThermalCategory::HvacHeating,
            )?;
        }
        let scaled_electric_w = step.electric_w;
        // Rule R1: Q from the already-computed real power, per component
        // (see `hvac::reactive`): compressor at the unit ZIP (pf 0.84),
        // blower/outdoor fan at pf 0.87, loop pump at pf 0.84. The ER
        // backup, pan heater, and resistive defrost elements are resistive
        // (pf 1.0) and contribute Q ≡ 0 — assigning them the compressor pf
        // would fabricate ~0.646·P_ER of phantom kvar during backup events.
        let reactive_power_var = self.zip.reactive_var_cached(
            &self.zip_pf_cache,
            step.compressor_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        ) + self.fan_zip.reactive_var_cached(
            &self.fan_zip_pf_cache,
            step.fan_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        ) + self.pump_zip.reactive_var_cached(
            &self.pump_zip_pf_cache,
            step.pump_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        if scaled_electric_w > 0.0 || reactive_power_var != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (scaled_electric_w),
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }
        let scaled_fuel_w = step.fuel_w;
        if scaled_fuel_w > 0.0
            && let Some(fuel_type) = self.backup_fuel_type
        {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type,
                consumption_w: scaled_fuel_w,
            })?;
        }

        // Record borehole heat exchange for transient ground model.
        // Heating mode: heat is extracted FROM the ground (negative Q in
        // Eskilson's convention). Only the heat-pump coil draws from the
        // ground; fan waste heat and backup resistance heat are indoor-side
        // gains and must not increase the recorded extraction.
        let borehole_heat_w = -(step.hp_capacity_w - step.compressor_w);
        self.source_temp
            .record_source_heat_rate(borehole_heat_w, dt_s);

        if self.operating_mode == OperatingMode::Off {
            self.cycle_off_steps += 1;
            self.hvac.runtime.time_at_current_speed_s = 0.0;
            self.hvac.update_prev_zone_temp(None);
        } else {
            self.cycle_on_steps += 1;
            self.run_time_s += dt.as_secs_f64();
            self.hvac.advance_speed_timer(dt.as_secs_f64());
        }

        if step.defrost_active {
            self.defrost_accumulator_s += dt.as_secs_f64();
        }

        self.defrost_active = step.defrost_active;
        self.defrost_time_fraction = step.defrost_time_fraction;

        // Telemetry reports delivered (post-DSE) thermal output for the conditioned zone.
        let dse = self.hvac.effective_duct_dse();
        let delivered_thermal_w = match &dynamic_delivery {
            Some(_) => served_thermal_output_w,
            None => served_thermal_output_w * dse,
        };
        // ASHRAE 152: duct_loss = served_capacity * (1 - dse).
        // Use the served hp + er capacity (pure pre-DSE thermal capacity) without
        // fan heat. The served thermal output includes fan heat, which is dissipated
        // at the indoor unit / zone side, not upstream in the duct; fan heat is not
        // subject to duct distribution losses.
        let served_capacity_w = served_hp_capacity_w + served_er_capacity_w;
        let duct_loss_w = match &dynamic_delivery {
            Some(delivery) => delivery.duct_loss_w,
            None => served_capacity_w * (1.0 - dse),
        };
        let duct_infiltration_w = dynamic_delivery
            .as_ref()
            .map_or(0.0, |delivery| delivery.infiltration_sensible_w);
        // OCHRE HVAC.py:1464-1467: ASHP heater Main Power = compressor-only (excludes ER).
        // For ASHP/MSHP: main_power = total_input - fan - er_backup - pan_heater.
        // OCHRE HVAC.py:575 defines main_power = total_input_w - fan_w.
        let main_power_w = step.compressor_w;
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            scaled_electric_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.thermal_output_w,
            tk::THERMAL_OUTPUT_W,
            delivered_thermal_w,
        );
        // A step whose ideal ER residual collapsed to zero is compressor-only:
        // the resolved HP-and-ER mode canonicalizes to `HeatingHP` before the
        // idle resolution, so the reported mode matches the delivered heat.
        if self.use_ideal
            && step.backup_er_w <= 0.0
            && step.fuel_w <= 0.0
            && step.backup_thermal_w <= 0.0
            && self.operating_mode == OperatingMode::HeatingHPAndER
        {
            self.operating_mode = OperatingMode::HeatingHP;
        }
        let original_mode = self.operating_mode;
        let has_nonzero_flow =
            scaled_electric_w > 0.0 || delivered_thermal_w != 0.0 || scaled_fuel_w > 0.0;
        self.operating_mode = self
            .operating_mode
            .resolve_idle(has_nonzero_flow, Some(delivered_thermal_w));
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.operating_mode.as_code(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.speed_index,
            tk::SPEED_INDEX,
            self.hvac.runtime.last_speed_index as f64,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_active,
            tk::DEFROST_ACTIVE,
            if step.defrost_active { 1.0 } else { 0.0 },
        );
        // COP per AHRI/SEER convention: excludes fan power from denominator.
        // Gross thermal output (pre-DSE) over compressor-only electric input.
        // DSE losses are a distribution inefficiency, not a reduction in equipment COP.
        // The numerator is the COMPRESSOR's own delivered heat - the HP's
        // capacity plus its fan heat - never the backup element's: during
        // combined HP+ER operation the ER's heat rode the numerator while
        // the denominator stayed compressor-only, and the reported COP
        // could exceed the compressor's physical COP (the clamp below
        // papering over the largest cases). A step with no compressor
        // input has no COP to report (None, the null cell).
        let hp_gross_thermal_w = step.hp_capacity_w + step.fan_w;
        let compressor_running = step.compressor_w > 1e-6;
        let cop = if compressor_running {
            Some(
                (hp_gross_thermal_w / step.compressor_w)
                    // AHRI 210/240-2023: ASHP heating COP ~1.5–5.0; clamp to [0.0, 10.0]
                    // to exclude physically impossible values from telemetry. Non-finite
                    // input survives the clamp: a NaN COP reaching telemetry is a typed
                    // error in every build.
                    .clamp(0.0, 10.0),
            )
        } else {
            None
        };
        if cop.is_some_and(|cop| !cop.is_finite()) {
            return Err(HaresError::InvariantViolation {
                check_name: "ashp_heater_cop_finite".to_string(),
                value: cop.unwrap_or(f64::NAN),
                tolerance: 0.0,
            });
        }
        // The telemetry channel keeps the 0.0 of a step with no compressor
        // input (it feeds no output column); the output cell's presence is
        // the core output's `cop: None` (null), never a 0.0 sentinel.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cop,
            tk::COP,
            cop.unwrap_or(0.0),
        );
        // Runtime fraction = PLR / PLF (EnergyPlus DXCoils.cc:9859): the
        // compressor runs that fraction of the step at full draw, which the
        // PLF-penalised power above already prices in. Only a step that runs
        // the compressor has a runtime fraction; ER-only, idle, and fully
        // curtailed steps report 0.0 even when ER heat keeps the mode active.
        let rtf = if compressor_running
            && matches!(
                self.operating_mode,
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
            ) {
            let plf = self.hvac.runtime.plf_state;
            if plf > 0.0 {
                (self.hvac.runtime.duty_cycle / plf).clamp(0.0, 1.0)
            } else {
                1.0
            }
        } else {
            0.0
        };
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_fraction,
            tk::RUNTIME_FRACTION,
            rtf,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.compressor_kw,
            tk::COMPRESSOR_KW,
            step.compressor_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.main_power_kw,
            tk::MAIN_POWER_KW,
            main_power_w,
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
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_time_fraction,
            tk::DEFROST_TIME_FRACTION,
            step.defrost_time_fraction,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_extra_power_w,
            tk::DEFROST_EXTRA_POWER_W,
            served_defrost_extra_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_q_w,
            tk::DEFROST_Q_W,
            served_defrost_q_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_capacity_multiplier,
            tk::DEFROST_CAPACITY_MULTIPLIER,
            step.defrost_capacity_multiplier,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_cycle_state,
            tk::DEFROST_CYCLE_STATE,
            self.defrost_cycle_tracker.state.code(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_accumulated_frost_s,
            tk::DEFROST_ACCUMULATED_FROST_S,
            self.defrost_cycle_tracker.accumulated_frost_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.defrost_elapsed_s,
            tk::DEFROST_ELAPSED_S,
            self.defrost_cycle_tracker.defrost_elapsed_s,
        );
        let sp = self.hvac.effective_setpoints();
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heating_setpoint_c,
            tk::HEATING_SETPOINT_C,
            sp.heating_c + self.dr_setpoint_offset_c,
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
            &mut self.telemetry_caches.fan_kw,
            tk::FAN_KW,
            step.fan_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pump_power_kw,
            tk::PUMP_POWER_KW,
            step.pump_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.backup_er_kw,
            tk::BACKUP_ER_KW,
            step.backup_er_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pan_heater_kw,
            tk::PAN_HEATER_KW,
            step.pan_heater_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.crankcase_kw,
            tk::CRANKCASE_KW,
            self.crankcase_heater_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.hp_capacity_w,
            tk::HP_CAPACITY_W,
            served_hp_capacity_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.er_capacity_w,
            tk::ER_CAPACITY_W,
            served_er_capacity_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.er_stages_on,
            tk::ER_STAGES_ON,
            step.er_stages_on as f64,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            scaled_fuel_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.max_capacity_fraction,
            tk::MAX_CAPACITY_FRACTION,
            self.hvac.control.max_capacity_fraction,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cap_ratio,
            tk::CAP_RATIO,
            step.cap_ratio,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cap_ratio_raw,
            tk::CAP_RATIO_RAW,
            step.cap_ratio_raw,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.eir_ratio,
            tk::EIR_RATIO,
            step.eir_ratio,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heating_latent_w,
            tk::HEATING_LATENT_W,
            served_latent_gain_w,
        );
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
        if served_latent_gain_w > 0.0 {
            tracing::debug!(
                heating_latent_w = served_latent_gain_w,
                "heating latent gain during defrost"
            );
        }
        let core_fuel_w = self.backup_fuel_type.map(|fuel_type| FuelPower {
            fuel_type,
            consumption_w: scaled_fuel_w.max(0.0),
        });
        let sp = self.hvac.effective_setpoints();
        let active_setpoint_c = match original_mode {
            OperatingMode::Heating => sp.heating_c + self.dr_setpoint_offset_c,
            OperatingMode::Cooling => sp.cooling_c,
            _ => sp.heating_c + self.dr_setpoint_offset_c,
        };
        write_ebm_telemetry(
            ebm_window,
            delivered_thermal_w,
            &mut self.telemetry,
            &mut self.telemetry_caches.helpers,
        )?;
        // The base commits only after the step's fallible work: a failed
        // step leaves the checkpointed state unchanged.
        self.last_nominal_draw_w = step.nominal_draw_w;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(scaled_electric_w.max(0.0))),
                reactive_power_var: Some(reactive_power_var),
                fuel_w: core_fuel_w,
                thermal_output_w: Some(delivered_thermal_w),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.operating_mode),
                soc: None,
                speed_index: Some(self.hvac.runtime.last_speed_index as u8),
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance {
                cop,
                main_power_w: Some(main_power_w),
            },
        };

        // Advance the DR duration once per successful step, at the step's end. The
        // thermal pipeline used to run `update_control` twice per step, so a
        // countdown there burned twice the event's wall time and the
        // post-event release landed after the solver-feedback phase.
        // Advancing here puts the release on the next step's first control
        // pass, ahead of the solve, and the step whose interval the event
        // covers keeps the event's own dispatch level. (Mirrors the
        // cooling core's step.)
        if let Some(remaining) = self.dr_duration_remaining_s {
            let next = remaining - dt.as_secs_f64();
            if next <= 0.0 {
                self.dr_duration_remaining_s = None;
                self.apply_dr_level(DRLevel::Normal);
            } else {
                self.dr_duration_remaining_s = Some(next);
            }
        }

        #[cfg(feature = "observe")]
        {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.startup_timer_reset_count,
                tk::STARTUP_TIMER_RESET_COUNT,
                self.hvac.runtime.startup.reset_count as f64,
            );
            tracing::debug!(
                operating_mode = ?self.operating_mode,
                startup_multiplier = self.hvac.runtime.startup.current_multiplier(),
                time_since_start_min = self.hvac.runtime.startup.time_since_start_min,
                c_d = self.hvac.runtime.startup.c_d,
                duty_cycle = self.hvac.runtime.duty_cycle,
                "ASHP heater startup ramp observe: mode vs timer state"
            );
        }

        // The committed step's electric-resistance strip delivery, read by
        // the observation vocabulary's `aux_strip_frac` until the next step.
        self.last_backup_er_w = Some(step.backup_er_w);
        Ok(())
    }

    fn compute_step(
        &mut self,
        env: &EnvironmentState,
        dt_s: f64,
        discrete_cycle: bool,
        step_defrost: Option<StepDefrost>,
    ) -> crate::Result<HeaterStep> {
        // The companion cooling compressor's runtime fraction belongs to this
        // step only: consume it once and clear it for the next step even if
        // the step returns early.
        let companion_compressor_rtf = self.companion_compressor_rtf;
        self.companion_compressor_rtf = 0.0;
        let dt_min = dt_s / 60.0;
        let zone = lookup_zone(env, self.hvac.config.served_zone()?)?;

        let speed_index = self.hvac.runtime.last_speed_index;
        let speed_frac = self.hvac.runtime.last_speed_frac;
        // The bracket's stage count is the heating capacity ladder's length:
        // `n_speed_stages()` reports one for `VariableSpeedIdeal`, which would
        // collapse every fractional blend onto the low stage.
        let num_speeds = self.hvac.config.heating_capacities_w.len().max(1);
        let is_discrete_speed_mode = self
            .hvac
            .config
            .speed_control_mode
            .is_discrete_multi_stage();
        self.telemetry.set_existing_cached(
            &mut self
                .telemetry_caches
                .helpers
                .high_side_curve_clamped_speed_frac,
            tk::HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC,
            0.0,
        );
        let (stage_capacity_w, stage_eir) = if matches!(
            self.hvac.config.speed_control_mode,
            SpeedControlMode::MultiSpeedInterpolated | SpeedControlMode::VariableSpeedIdeal
        ) {
            (
                self.hvac.interpolated_capacity(
                    &self.hvac.config.heating_capacities_w,
                    speed_index,
                    speed_frac,
                ),
                self.hvac.interpolated_eir(speed_index, speed_frac),
            )
        } else {
            (
                HvacEquipment::capacity_at_stage(
                    &self.hvac.config.heating_capacities_w,
                    speed_index,
                ),
                self.hvac.eir_at_stage(speed_index),
            )
        };

        let mut gross_ideal_capacity_w = self.hvac.pre_dse_capacity_w(self.ideal_capacity_w);
        let dynamic_ducts_active = self.hvac.dynamic_ducts_active() && self.use_ideal;
        // Forced modes own their stage selection; only solver-driven staging
        // reselects a discrete ideal bracket. Dynamic ducts own their own
        // inverse operating point, so the static bracket policies stay off.
        let ideal_discrete_call = self.use_ideal
            && !dynamic_ducts_active
            && self.ctrl_mode_override.is_none()
            && is_discrete_speed_mode
            && num_speeds > 1
            && self.ideal_capacity_w > f64::EPSILON
            && gross_ideal_capacity_w > f64::EPSILON;
        // Capacity and EIR biquadratic curves, blended across the speed bracket
        // by the selection's `speed_frac` (OCHRE HVAC.py:1044-1050). Only the
        // continuous-speed modes carry a bracket weight; the two-speed modes
        // read one curve, except the ideal discrete multi-stage path which
        // passes its bracket weight directly so the high stage curve is
        // evaluated. The capacity pair is evaluated first because PLR is
        // derived from the biquadratic-corrected capacity.
        let curve_speed_frac = if ideal_discrete_call {
            speed_frac
        } else {
            self.hvac.curve_interpolation_frac(speed_frac)
        };
        let source_temp_c = self.source_temp.compute(env);
        let cap_eval = self.hvac.interpolated_biquadratic(
            speed_index * 2,
            curve_speed_frac,
            num_speeds,
            zone.temperature_c,
            source_temp_c,
            1.0,
        );
        let eir_eval = self.hvac.interpolated_biquadratic(
            speed_index * 2 + 1,
            curve_speed_frac,
            num_speeds,
            zone.temperature_c,
            source_temp_c,
            1.0,
        );
        publish_high_side_curve_clamp(
            &mut self.telemetry,
            &mut self.telemetry_caches.helpers,
            "heating",
            cap_eval.high_side_clamped || eir_eval.high_side_clamped,
            speed_index,
            num_speeds,
            speed_frac,
        );
        let cap_ratio = cap_eval.flow_adjusted;
        // The raw capacity ratio (pre output-clamp) feeds CAP_RATIO_RAW so a
        // diagnostic can tell a clamped-zero from a genuine near-zero value.
        let cap_ratio_raw = cap_eval.raw;

        // Derive PLR from the solver's ideal capacity request; a step with no
        // request keeps the committed thermostat duty.
        let steady_capacity_w = (stage_capacity_w * cap_ratio).max(0.0);
        // Outside a forced heating call, an arrived zero or wrong-sign request
        // suppresses every active heating component, not just the PLR-derived
        // coil output. Direct equipment callers need not run the sequential
        // staging refresh, so
        // the loop pump and supplemental heat cannot key off the committed
        // thermostat mode alone.
        let ideal_request_holds_off = self.ideal_request_holds_off();
        let hp_on_control = !ideal_request_holds_off
            && self.hvac.control.max_capacity_fraction > 0.0
            && matches!(
                self.operating_mode,
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
            );
        let er_on = !ideal_request_holds_off
            && matches!(
                self.operating_mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            );
        let ideal_variable_speed_call = self.hvac.config.speed_control_mode
            == SpeedControlMode::VariableSpeedIdeal
            && self.use_ideal
            && !dynamic_ducts_active
            && gross_ideal_capacity_w > f64::EPSILON;
        let discrete_operating_point = if ideal_discrete_call && hp_on_control {
            Some(self.hp_available_operating_point_at_step(
                env,
                HpCurveSelection {
                    curve_capacity_w: 0.0,
                    stage_capacity_w: 0.0,
                    speed_index,
                    speed_frac,
                    zone_temp_c: zone.temperature_c,
                    selected_plr: None,
                    discrete_ideal_bracket: true,
                },
                Some(gross_ideal_capacity_w),
                step_defrost,
            ))
        } else {
            None
        };
        // The ideal path folds the defrost capacity derate into the available
        // capacity before the PLR and the ER demand, so frost loss bounds the
        // compressor output and drives the backup whenever it drops the
        // available capacity below the request.
        let ideal_post_defrost_steady_w = if self.use_ideal {
            match step_defrost {
                Some(step) => self.post_defrost_capacity_w(&step, steady_capacity_w),
                None => steady_capacity_w,
            }
        } else {
            steady_capacity_w
        };
        let ideal_element_capacity_w = if hp_on_control {
            self.continuous_defrost_element_capacity_w(step_defrost.as_ref())
        } else {
            0.0
        };
        let mut dynamic_plr_override: Option<f64> = None;
        let mut dynamic_er_override: Option<f64> = None;
        if self.hvac.dynamic_ducts_active()
            && self.use_ideal
            && self.ideal_capacity_w > f64::EPSILON
            && !ideal_request_holds_off
        {
            let hp_allowed = self.hvac.control.max_capacity_fraction > 0.0
                && matches!(
                    self.operating_mode,
                    OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
                );
            let er_allowed = matches!(
                self.operating_mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            );
            if let Some(outcome) = self.resolve_dynamic_heater_ideal(
                env,
                step_defrost,
                DynamicHeaterStaging {
                    speed_index,
                    speed_frac,
                    hp_allowed,
                    er_allowed,
                },
                self.ideal_capacity_w,
            )? {
                match outcome {
                    DynamicHeaterOutcome::StaticFallback { served_fraction } => {
                        gross_ideal_capacity_w = if served_fraction > 0.0 {
                            self.ideal_capacity_w / served_fraction
                        } else {
                            0.0
                        };
                    }
                    DynamicHeaterOutcome::Dynamic(decision) => {
                        let held_off = decision.held_off || (!decision.hp_on && !decision.er_on);
                        dynamic_plr_override = Some(if held_off { 0.0 } else { decision.plr });
                        dynamic_er_override =
                            Some(if held_off { 0.0 } else { decision.er_thermal_w });
                    }
                }
            }
        }
        // The bracket's duty cycle describes the compressor's operating point.
        // When the compressor is off (ER-only), the fan must instead follow the
        // delivered ER load, so the ER-only case falls through to the
        // load-fraction denominator below rather than the bracket duty.
        let plr = if ideal_request_holds_off {
            self.hvac.runtime.duty_cycle = 0.0;
            0.0
        } else if let Some(p) = dynamic_plr_override {
            self.hvac.runtime.duty_cycle = p;
            p
        } else if let Some(point) = discrete_operating_point {
            let p = point.part_load_ratio;
            self.hvac.commit_speed_selection(SpeedSelection {
                speed_index: point.speed_index,
                speed_frac: point.speed_frac,
                part_load_ratio: p,
            });
            self.hvac.runtime.duty_cycle = p;
            p
        } else if ideal_variable_speed_call && hp_on_control {
            if ideal_element_capacity_w > 0.0 {
                // The gross-request bracket supplies the curves, but its duty
                // must close coil plus element heat rather than coil alone.
                let p = self.ideal_part_load_ratio(
                    gross_ideal_capacity_w,
                    ideal_post_defrost_steady_w,
                    ideal_element_capacity_w,
                    stage_capacity_w,
                    speed_index,
                );
                // Write back so telemetry, RTF reporting, and checkpoints see
                // the solver-derived operating point.
                self.hvac.runtime.duty_cycle = p;
                p
            } else {
                // Without a continuous element, preserve the bracket's duty.
                self.hvac.runtime.duty_cycle.clamp(0.0, 1.0)
            }
        } else if self.has_authoritative_ideal_request() {
            // An authoritative arrived ideal request derives PLR from
            // biquadratic-corrected capacity at current conditions. Outside a
            // forced heating call a zero or wrong-sign request clamps to zero
            // rather than falling through to the committed thermostat duty; a
            // forced heating call treats such a request as non-authoritative
            // and reaches the full-duty fallback instead. When ER is also on,
            // HP runs at full available capacity first; ER fills the residual.
            // Do not inflate the denominator with ER rated capacity.
            let hp_denominator = if er_on && !hp_on_control {
                self.backup_capacity_w
            } else {
                ideal_post_defrost_steady_w
            };
            let p = self.ideal_part_load_ratio(
                gross_ideal_capacity_w,
                hp_denominator,
                ideal_element_capacity_w,
                stage_capacity_w,
                speed_index,
            );
            // Write back so telemetry and RTF reporting see the solver-derived value.
            self.hvac.runtime.duty_cycle = p;
            p
        } else {
            self.hvac.runtime.duty_cycle.clamp(0.0, 1.0)
        };
        // Part-load cycling degradation applies only while the compressor runs.
        // With the compressor off (ER-only or idle) the neutral PLF = 1.0 keeps
        // the cycling factor out of the step's telemetry instead of degrading a
        // machine that is not running.
        let plf = if let Some(point) = discrete_operating_point {
            if point.discrete.is_some_and(|bracket| bracket.full_on) {
                self.hvac.runtime.plf_state = 1.0;
                1.0
            } else {
                self.hvac.part_load_factor(plr)
            }
        } else if hp_on_control {
            self.hvac.part_load_factor(plr)
        } else {
            self.hvac.runtime.plf_state = 1.0;
            1.0
        };

        // EIR curve: divide by PLF -- cycling reduces efficiency.
        let (stage_eir, eir_ratio) = if let Some(point) = discrete_operating_point {
            (point.stage_eir, point.eir_ratio)
        } else {
            let eir_ratio_base = eir_eval.flow_adjusted;
            let eir_ratio = if plf > 0.0 {
                eir_ratio_base / plf
            } else {
                eir_ratio_base
            };
            (stage_eir, eir_ratio)
        };

        let hp_on = hp_on_control;

        let ideal_defrost_active = self.use_ideal
            && step_defrost.is_some_and(|step| step.weather.active || step.discrete_defrosting);
        let (staged_capacity_w, startup_multiplier) = if let Some(point) = discrete_operating_point
        {
            let steady_capacity_w = point
                .discrete
                .map_or(ideal_post_defrost_steady_w, |bracket| {
                    bracket.steady_post_capacity_w
                });
            let staged_capacity_w = self.hvac.apply_startup_capacity_degradation(
                steady_capacity_w,
                dt_min,
                hp_on_control,
            );
            let startup_multiplier = if steady_capacity_w > 0.0 {
                staged_capacity_w / steady_capacity_w
            } else if ideal_defrost_active {
                let mut startup = self.hvac.runtime.startup;
                startup.capacity_multiplier(hp_on_control, dt_min)
            } else {
                1.0
            };
            (staged_capacity_w, startup_multiplier)
        } else {
            let staged_capacity_w = self.hvac.apply_startup_capacity_degradation(
                ideal_post_defrost_steady_w,
                dt_min,
                hp_on_control,
            );
            let startup_multiplier = if ideal_post_defrost_steady_w > 0.0 {
                staged_capacity_w / ideal_post_defrost_steady_w
            } else if ideal_defrost_active {
                let mut startup = self.hvac.runtime.startup;
                startup.capacity_multiplier(hp_on_control, dt_min)
            } else {
                1.0
            };
            (staged_capacity_w, startup_multiplier)
        };
        #[cfg(debug_assertions)]
        {
            if self.operating_mode == OperatingMode::HeatingER {
                assert!(
                    !self.hvac.runtime.startup.was_on,
                    "startup ramp: compressor must be off during ER-only operation, \
                     but was_on=true"
                );
            }
        }
        // OCHRE HVAC.py:1156 -- clip to capacity_max * ext_capacity_frac.
        let capacity_ceiling =
            ideal_post_defrost_steady_w * self.hvac.control.max_capacity_fraction;
        let ideal_variable_speed_delivery = hp_on && ideal_variable_speed_call;
        // The continuous resistive-defrost element's zone heat at the
        // operating point's runtime fraction. Both ideal arms derive duty
        // through `ideal_part_load_ratio`; the variable-speed path also nets
        // this heat from its direct compressor-delivery request.
        let continuous_defrost_heat_w = if ideal_variable_speed_delivery {
            ideal_element_capacity_w
                * if plf > 0.0 {
                    (plr / plf).clamp(0.0, 1.0)
                } else {
                    1.0
                }
        } else {
            0.0
        };
        let mut defrost_power_capacity_w = None;
        let mut hp_capacity_w = if let Some(point) = discrete_operating_point {
            if ideal_defrost_active {
                defrost_power_capacity_w = Some(point.power_capacity_w);
            }
            point.capacity_w
        } else if ideal_variable_speed_delivery {
            // The bracket supplies the EIR/PLF operating point; ideal control
            // delivers the request itself. Interpolating nominal capacity and
            // its ratio separately can make their product differ from that
            // request, so the selected bracket cannot be the delivery ceiling.
            // The compressor fills only the request the element does not cover.
            let max_speed_index = num_speeds - 1;
            let max_stage_capacity_w = HvacEquipment::capacity_at_stage(
                &self.hvac.config.heating_capacities_w,
                max_speed_index,
            );
            let max_cap_eval = self.hvac.interpolated_biquadratic(
                max_speed_index * 2,
                0.0,
                num_speeds,
                zone.temperature_c,
                source_temp_c,
                1.0,
            );
            let max_capacity_w = (max_stage_capacity_w * max_cap_eval.flow_adjusted).max(0.0);
            let compressor_request_w =
                (gross_ideal_capacity_w - continuous_defrost_heat_w).max(0.0);
            if ideal_defrost_active {
                defrost_power_capacity_w = if ideal_element_capacity_w > 0.0 {
                    let pre_defrost_ceiling =
                        steady_capacity_w * self.hvac.control.max_capacity_fraction;
                    Some((steady_capacity_w * startup_multiplier * plr).min(pre_defrost_ceiling))
                } else {
                    let pre_defrost_ceiling =
                        max_capacity_w * self.hvac.control.max_capacity_fraction;
                    Some(compressor_request_w.clamp(0.0, pre_defrost_ceiling) * startup_multiplier)
                };
            }
            let max_post_defrost_w = match step_defrost {
                Some(step) => self.post_defrost_capacity_w(&step, max_capacity_w),
                None => max_capacity_w,
            };
            let ideal_ceiling = max_post_defrost_w * self.hvac.control.max_capacity_fraction;
            compressor_request_w.clamp(0.0, ideal_ceiling) * startup_multiplier
        } else if hp_on {
            if ideal_defrost_active {
                let pre_defrost_staged_w = steady_capacity_w * startup_multiplier;
                let pre_defrost_ceiling =
                    steady_capacity_w * self.hvac.control.max_capacity_fraction;
                defrost_power_capacity_w = Some(
                    (pre_defrost_staged_w * plr)
                        .max(0.0)
                        .min(pre_defrost_ceiling),
                );
            }
            (staged_capacity_w * plr).max(0.0).min(capacity_ceiling)
        } else {
            0.0
        };

        // EnergyPlus computes compressor power from pre-defrost TotCap and
        // runtime. The defrost capacity derate bounds delivered heat only; it
        // must not reduce the power base a second time. Non-ideal operation
        // keeps its existing pre-derate capacity here as well.
        let power_capacity_w = defrost_power_capacity_w.unwrap_or(hp_capacity_w);
        let mut hp_electric_w = if hp_on {
            (power_capacity_w * stage_eir * eir_ratio).max(0.0)
        } else {
            0.0
        };
        let fan_stage_capacity_w = if self.operating_mode == OperatingMode::HeatingER {
            self.er_only_fan_capacity_w(stage_capacity_w)
        } else {
            stage_capacity_w
        };
        let airflow_m3_s = self.hvac.airflow_m3_s_for_capacity_w(fan_stage_capacity_w);
        let mut fan_power_w = if let Some(point) = discrete_operating_point {
            point.discrete.map_or(0.0, |bracket| bracket.fan_power_w)
        } else {
            self.hvac.fan_power_w(airflow_m3_s) * plr
        };

        let mut defrost_active = false;
        let mut defrost_time_fraction = 0.0;
        let mut defrost_extra_power_w = 0.0;
        let mut defrost_q_w = 0.0;
        let mut defrost_capacity_multiplier = 1.0;
        let mut latent_gain_w = 0.0;

        // ONE defrost model owns the per-step multipliers, selected by the
        // defrost config. With the discrete frost cycle enabled,
        // evaluate_defrost feeds only the frost accumulator and the cycle's
        // phases apply the multipliers exactly once per step (full-intensity
        // events, the bare frost derate between them). With it disabled the
        // continuous model's average applies directly. The coarse-dt guard:
        // a step longer than the cycle's event cannot resolve it (the event
        // occupies whole steps and the realized duty quantizes upward), so
        // above the boundary the continuous model owns the multipliers and
        // the tracker stays dormant
        // (`DefrostCycleTracker::resolves_event_at`; the defrost entry in
        // docs/PHYSICS_DECISIONS.md records the decision). Ordinary off steps
        // keep the FSM advancing (so defrost completes on elapsed time), while
        // an authoritative ideal hold-off rolls back the speculative advance at
        // the service boundary. Multipliers apply only during actual compressor
        // operation, otherwise the equipment reports phantom draw while
        // commanded off.
        let is_discrete_defrosting = discrete_cycle
            && self.defrost_cycle_tracker.is_defrosting()
            && hp_on
            && power_capacity_w > 0.0;

        // The weather evaluation was computed once in `step_inner`; here it is
        // composed with the step's compressor capacity and runtime fraction.
        // The runtime fraction is `PLR / PLF` (EnergyPlus DXCoils.cc:9859); the
        // defrost draw scales with it because frost builds on compressor run
        // time, not elapsed time (DXCoils.cc:11513).
        let rtf = if plf > 0.0 {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let defrost = if hp_on {
            // The activation guard needs the compressor's actual pre-defrost
            // delivery, not its post-defrost heat: a discrete event collapses
            // the latter to zero while the compressor still runs, whereas a
            // zero external capacity ceiling collapses the former and must
            // suppress defrost draw too.
            match step_defrost {
                Some(step) => step
                    .weather
                    .resolve(&self.defrost_config, power_capacity_w, rtf),
                None => DefrostResult::inactive(),
            }
        } else {
            DefrostResult::inactive()
        };

        if is_discrete_defrosting {
            defrost_active = true;
            defrost_time_fraction = 1.0; // full timestep is in defrost

            match self.defrost_config.strategy {
                DefrostStrategy::ReverseCycle => {
                    // Reverse-cycle: compressor reverses; zone capacity = 0 (no net
                    // heating or cooling). Electric power is the defrost draw.
                    // EnergyPlus ERM 26.1 - Coils: Single-Speed Electric DX Air
                    // Heating Coil - Defrost Operation averages this penalty as
                    // extra_power_w over the timestep; the discrete event
                    // concentrates that same average into the event window: the
                    // draw is the continuous average divided by the duty it was
                    // averaged over, so the defrost-electric integral matches the
                    // continuous model's exactly.
                    defrost_capacity_multiplier = 0.0;
                    defrost_q_w = 0.0;
                    let duty = if defrost.active && defrost.time_fraction > 0.0 {
                        defrost.time_fraction
                    } else {
                        // Conditions dried up mid-event: divide by the
                        // accumulator's smoothed duty instead.
                        self.defrost_cycle_tracker
                            .ewma_time_fraction
                            .max(f64::EPSILON)
                    };
                    let average_power_w = if defrost.active {
                        defrost.extra_power_w
                    } else if power_capacity_w > 0.0 {
                        // Current weather no longer activates defrost, but the
                        // elapsed-time event still runs. Its weather evaluation
                        // retains the power terms even though `resolve` correctly
                        // returns an inactive result for a new event.
                        step_defrost.map_or(0.0, |step| step.weather.power_at_runtime(rtf))
                    } else {
                        0.0
                    };
                    defrost_extra_power_w = average_power_w / duty;
                    hp_capacity_w = 0.0;
                    hp_electric_w = defrost_extra_power_w;
                }
                DefrostStrategy::Resistive => {
                    // Compressor off; resistive element defrosts outdoor coil.
                    defrost_capacity_multiplier = 0.0;
                    defrost_q_w = 0.0;
                    defrost_extra_power_w = self.defrost_config.resistive_defrost_capacity_w
                        + self.defrost_config.defrost_power_w;
                    hp_capacity_w = 0.0;
                    // Resistive defrost power is tracked in defrost_extra_power_w for
                    // telemetry; it is also included in the total electric_w via the
                    // Resistive er_capacity_w path (EIR=1.0 for electric resistance).
                    hp_electric_w = 0.0;
                }
            }
        } else if hp_on {
            if defrost.active {
                // The ideal path already folded the capacity derate into
                // `ideal_post_defrost_steady_w`; only its input-power
                // multiplier is applied here.
                let power_multiplier = self.defrost_power_multiplier(discrete_cycle, &defrost);
                if discrete_cycle {
                    // Discrete Accumulating phase: the bare frost derate and
                    // the melt term, without the continuous model's duty
                    // factor, because the duty is the FSM's events, and
                    // stacking the duty factor here would apply the penalty
                    // twice. No average defrost power either: the event draw
                    // carries it. The time fraction stays the
                    // frost-conditions estimate for the defrost-recovery
                    // latent divergence.
                    defrost_active = true;
                    defrost_time_fraction = defrost.time_fraction;
                    defrost_extra_power_w = 0.0;
                    defrost_q_w = defrost.q_defrost_w;
                    defrost_capacity_multiplier = self.accumulating_capacity_multiplier(
                        defrost.capacity_multiplier,
                        defrost.time_fraction,
                    );

                    hp_electric_w *= power_multiplier;
                } else {
                    defrost_active = true;
                    defrost_time_fraction = defrost.time_fraction;
                    defrost_extra_power_w = defrost.extra_power_w;
                    defrost_q_w = defrost.q_defrost_w;
                    defrost_capacity_multiplier = defrost.capacity_multiplier;

                    hp_electric_w = hp_electric_w * power_multiplier + defrost.extra_power_w;
                }
            }

            if er_on {
                self.hvac.config.supply_air_temp_c = HvacEquipmentType::AshpHeatPumpAux
                    .default_supply_air_temp_c(env.weather.outdoor_temp_c);
            }
        } else if er_on {
            self.hvac.config.supply_air_temp_c = HvacEquipmentType::AshpHeatPumpAux
                .default_supply_air_temp_c(env.weather.outdoor_temp_c);
            hp_capacity_w = 0.0;
            hp_electric_w = 0.0;
        } else {
            hp_capacity_w = 0.0;
            hp_electric_w = 0.0;
            fan_power_w = 0.0;
        }

        // The discrete resistive element's zone share serves the request before
        // backup is sized. It is added to reported ER capacity below, not stacked
        // on top of a full-request backup residual.
        let (defrost_resistive_thermal_w, _defrost_melt_loss_w) = if is_discrete_defrosting
            && self.defrost_config.strategy == DefrostStrategy::Resistive
        {
            resistive_defrost_destination(
                self.defrost_config.resistive_defrost_capacity_w,
                self.defrost_config.resistive_defrost_zone_fraction,
            )
        } else {
            (0.0, 0.0)
        };

        // A continuous resistive element delivers its runtime-scaled zone
        // share outside the compressor's capacity, startup, and PLR composition
        // for both Timed and OnDemand control modes. Discrete events already
        // carry their zone share separately above.
        let continuous_resistive_defrost = !discrete_cycle
            && !is_discrete_defrosting
            && defrost.active
            && self.defrost_config.control != DefrostControl::Disabled
            && self.defrost_config.strategy == DefrostStrategy::Resistive;
        let mut continuous_defrost_thermal_w = if continuous_resistive_defrost {
            (-defrost.q_defrost_w).max(0.0)
        } else {
            0.0
        };

        // The solver's request is a continuous thermal target: the element fills
        // the exact residual after HP capacity and indoor fan heat (both
        // delivered to the zone), clamped to the rated backup capacity.
        // `er_stages_on` reports the minimum stages whose combined rating covers
        // that residual; it does not quantize the thermal fill to a stage boundary.
        // OCHRE HVAC.py:1404-1405 (ASHPHeater.update_er_capacity): the ideal mode
        // uses continuous residual fill, which this branch matches.
        let mut er_capacity_w;
        let mut er_stages_on: u8 = 0;
        if er_on && self.has_authoritative_ideal_request() {
            let residual_w = if let Some(dynamic_er_w) = dynamic_er_override {
                dynamic_er_w.max(0.0)
            } else {
                (gross_ideal_capacity_w.max(0.0)
                    - hp_capacity_w
                    - fan_power_w
                    - defrost_resistive_thermal_w
                    - continuous_defrost_thermal_w)
                    .max(0.0)
            };
            er_capacity_w = residual_w.min(self.backup_capacity_w);
            // `er_stage_capacity_w` is strictly positive whenever `er_capacity_w`
            // is (it is derived from the same positive `backup_capacity_w` and
            // `er_stages`), so the ratio never divides by zero.
            er_stages_on = if er_capacity_w <= 0.0 {
                0
            } else {
                ((er_capacity_w / self.er_stage_capacity_w).ceil() as u8)
                    .clamp(1, self.er_stages.max(1))
            };
        } else if er_on {
            // Without an arrived solver request, forced and thermostat calls
            // energize every backup stage at full rated capacity.
            er_capacity_w = self.backup_capacity_w;
            er_stages_on = self.er_stages;
        } else {
            er_capacity_w = 0.0;
        }

        if defrost_resistive_thermal_w > 0.0 {
            er_capacity_w += defrost_resistive_thermal_w;
        }
        // Electric power for the defrost resistive element (if Resistive strategy).
        // This is separate from the backup ER: the defrost heater's EIR is 1.0
        // (pure electric resistance), and its thermal output was added to
        // er_capacity_w above. The backup ER's electric draw uses backup_eir,
        // so we must subtract the defrost portion before computing er_power_w.
        let mut defrost_resistive_electric_w = if is_discrete_defrosting
            && self.defrost_config.strategy == DefrostStrategy::Resistive
        {
            self.defrost_config.resistive_defrost_capacity_w + self.defrost_config.defrost_power_w
        } else {
            0.0
        };
        let er_power_w = (er_capacity_w - defrost_resistive_thermal_w).max(0.0) * self.backup_eir;
        let mut backup_thermal_w = (er_capacity_w - defrost_resistive_thermal_w).max(0.0);

        // OCHRE MinisplitAHSPHeater.calculate_power_and_heat
        // (HVAC.py:1489-1497) conditions the pan heater on ambient
        // temperature and the rated draw alone -- never on compressor
        // operation -- so the draw persists through compressor-off steps
        // (winter standby) and ER-only operation. It joins the electric
        // sum only ("no impact on sensible heat", HVAC.py:1493). The
        // de-energized bus removes the supply the same way it does in the
        // reference: the base equipment's run_zip zeroes the whole electric
        // draw at zero volts (Equipment.py:201-202), so an islanded
        // (energized) bus keeps the draw and a dead one drops it, as with
        // the AC crankcase heater.
        self.pan_heater_on = matches!(self.variant, HeaterVariant::Minisplit)
            && env.grid.bus_energized(self.electrical_bus_id())
            && env.weather.outdoor_temp_c < self.pan_heater_temp_c
            && self.hvac.config.space_fraction > 0.0;
        let mut pan_heater_w = if self.pan_heater_on {
            self.pan_heater_w
        } else {
            0.0
        };

        let backup_is_fuel = self.backup_is_fuel();
        let mut er_electric_w = if backup_is_fuel { 0.0 } else { er_power_w };
        let mut fuel_w = if backup_is_fuel { er_power_w } else { 0.0 };

        // Continuous resistive-defrost draw belongs to the element rather than
        // the compressor. Accumulating discrete operation meters no average
        // event draw, so only the non-discrete path has a component to split.
        let mut continuous_defrost_electric_w = if continuous_resistive_defrost {
            hp_electric_w -= defrost.extra_power_w;
            defrost.extra_power_w
        } else {
            0.0
        };

        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the compressor motor evaluates the unit row at
        // the ACTUAL bus voltage: the recorded Hajagos & Danai row, as
        // fitted: its deep-sag elevation is the measured static draw of
        // the family; the blower/outdoor fan and loop pump motors evaluate
        // their own component rows; the resistive sub-components (the ER
        // backup element, the pan heater, the resistive defrost element)
        // evaluate the impedance share, P = V²/R, and the ER's delivered
        // heat follows its scaled draw. The compressor's thermal delivery
        // is the equipment's own physics. The control composition below
        // (duty, load fraction, power limit) acts on the values it sees;
        // the multiplicative parts commute with this response.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let (motor_multiplier, fan_multiplier, resistive_multiplier) =
            self.voltage_response_multipliers(env);
        hp_electric_w *= motor_multiplier;
        fan_power_w *= fan_multiplier;
        er_capacity_w *= resistive_multiplier;
        backup_thermal_w *= resistive_multiplier;
        er_electric_w *= resistive_multiplier;
        pan_heater_w *= resistive_multiplier;
        defrost_resistive_electric_w *= resistive_multiplier;
        continuous_defrost_thermal_w *= resistive_multiplier;
        continuous_defrost_electric_w *= resistive_multiplier;
        // Keep the published defrost component on the same served basis as
        // the electric sum. Reverse-cycle draw follows the compressor motor;
        // every resistive element follows its own impedance response.
        if (is_discrete_defrosting && self.defrost_config.strategy == DefrostStrategy::Resistive)
            || continuous_resistive_defrost
        {
            defrost_extra_power_w *= resistive_multiplier;
        } else {
            defrost_extra_power_w *= motor_multiplier;
        }

        // Gross output including fan waste heat (OCHRE HVAC.py line 543).
        // zone_heat_fractions (set from duct_dse during init) distributes
        // this to conditioned and duct zones in write_zone_thermal_contributions.
        let mut thermal_output_w =
            hp_capacity_w + continuous_defrost_thermal_w + er_capacity_w + fan_power_w;
        let mut electric_w = hp_electric_w
            + continuous_defrost_electric_w
            + er_electric_w
            + fan_power_w
            + pan_heater_w
            + defrost_resistive_electric_w;
        // COP per AHRI/SEER convention: excludes fan power from denominator.
        // Track compressor-only kW separately so scaling stays consistent with electric_w.
        let mut compressor_w = hp_electric_w;
        let mut fan_w = fan_power_w;
        let mut backup_er_w = er_electric_w;
        let mut step_pan_heater_w = pan_heater_w;
        let mut step_hp_capacity_w = hp_capacity_w;
        let mut step_continuous_defrost_thermal_w = continuous_defrost_thermal_w;
        let mut step_er_capacity_w = er_capacity_w;
        let mut step_backup_thermal_w = backup_thermal_w;

        // Apply control multipliers: DutyCycle (sticky) × LoadFraction (transient)
        // × DR load fraction × DR duty cycle.
        // ER is on/off -- not modulatable -- so only compressor and fan are scaled.
        // The discrete resistive defrost element is likewise a protective,
        // deterministic draw (it must fully clear the outdoor coil): like ER it
        // is on/off and exempt from duty-cycle curtailment. Its thermal output
        // is already carried unscaled inside er_capacity_w (see the Resistive
        // branch above), so the electric side must stay unscaled too. The
        // continuous element follows the compressor's load curtailment and is
        // included in the modulated groups above.
        let effective_load = self.ctrl_duty_cycle
            * self.ctrl_load_fraction
            * self.dr_load_fraction
            * self.dr_duty_cycle;
        if effective_load < 1.0 {
            let hp_thermal = hp_capacity_w + continuous_defrost_thermal_w + fan_power_w;
            let er_thermal = er_capacity_w;
            thermal_output_w = hp_thermal * effective_load + er_thermal;
            let hp_electric =
                hp_electric_w + continuous_defrost_electric_w + fan_power_w + pan_heater_w;
            let er_electric = er_electric_w + defrost_resistive_electric_w;
            electric_w = hp_electric * effective_load + er_electric;
            compressor_w *= effective_load;
            fan_w *= effective_load;
            step_pan_heater_w *= effective_load;
            step_hp_capacity_w *= effective_load;
            step_continuous_defrost_thermal_w *= effective_load;
            if !(is_discrete_defrosting
                && self.defrost_config.strategy == DefrostStrategy::Resistive)
            {
                defrost_extra_power_w *= effective_load;
            }
            // backup_er_w, fuel_w, step_er_capacity_w, and
            // defrost_resistive_electric_w are not scaled (on/off elements)
        }

        // The moment's reference components: the same state's component
        // draws at the reference voltage, captured before the power limit
        // rewrites the scaled composition. This engine applies the limit to
        // the SCALED draw (the cap clamps the final watts), so the cap's
        // ratio is not a voltage response: the base must replay the limit's
        // composition on these nominal components rather than divide the
        // capped values back through their rows.
        let compressor_nominal_w = compressor_w / motor_multiplier;
        let continuous_defrost_nominal_w =
            continuous_defrost_electric_w * effective_load / resistive_multiplier;
        let fan_nominal_w = fan_w / fan_multiplier;
        let pan_nominal_w = step_pan_heater_w / resistive_multiplier;
        let backup_nominal_w = backup_er_w / resistive_multiplier;
        let defrost_nominal_w = defrost_resistive_electric_w / resistive_multiplier;
        let fuel_nominal_w = fuel_w;

        // Apply PowerLimit (sticky): shed ER first (it is on/off, not modulatable),
        // then scale HP+fan proportionally only if still over limit after shedding ER.
        // For fuel backup, electric_w excludes ER (fuel_w carries it); the limit
        // still triggers ER shedding when fuel_w would exceed the threshold, removing
        // the thermal contribution, but the electric draw is unaffected.
        let mut power_limit_ratio = 1.0;
        if self.ctrl_power_limit_w.is_finite() {
            let total_w = electric_w + (fuel_w);
            if self.power_limit_sheds_backup(total_w) {
                let hp_electric_w = electric_w - backup_er_w;
                let hp_only_total_w = hp_electric_w; // fuel ER already shed in this branch
                if hp_only_total_w <= self.ctrl_power_limit_w {
                    // Shedding ER alone is sufficient.
                    electric_w = hp_electric_w;
                    thermal_output_w -= step_backup_thermal_w;
                    step_er_capacity_w -= step_backup_thermal_w;
                    backup_er_w = 0.0;
                    fuel_w = 0.0;
                    step_backup_thermal_w = 0.0;
                    er_stages_on = 0;
                } else {
                    // Still over limit after shedding ER; scale HP+fan+pan proportionally.
                    let backup_thermal_w = step_backup_thermal_w;
                    backup_er_w = 0.0;
                    fuel_w = 0.0;
                    step_backup_thermal_w = 0.0;
                    er_stages_on = 0;
                    let ratio = self.ctrl_power_limit_w / hp_only_total_w.max(f64::MIN_POSITIVE);
                    power_limit_ratio = ratio;
                    electric_w = self.ctrl_power_limit_w;
                    thermal_output_w = (thermal_output_w - backup_thermal_w) * ratio;
                    step_er_capacity_w = (step_er_capacity_w - backup_thermal_w) * ratio;
                    compressor_w *= ratio;
                    fan_w *= ratio;
                    step_pan_heater_w *= ratio;
                    step_hp_capacity_w *= ratio;
                    step_continuous_defrost_thermal_w *= ratio;
                    defrost_extra_power_w *= ratio;
                }
            }
        }

        if er_on && hp_on {
            self.hvac.config.supply_air_temp_c = HvacEquipmentType::AshpHeatPumpAux
                .default_supply_air_temp_c(env.weather.outdoor_temp_c);
        } else if hp_on {
            self.hvac.update_supply_air_temp(env);
        }

        // Crankcase heater: a standby resistive load whose draw sees the
        // shared compressor's final delivered runtime fraction after duty,
        // demand response, and the power limit. ER-only and compressor-off
        // steps leave the compressor stopped, so the heater runs at full
        // rating. The drawn power is outside the power limit and contributes
        // no zone heat or reactive power.
        let compressor_running = compressor_w > 1e-6;
        let heating_rtf = if compressor_running
            && matches!(
                self.operating_mode,
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
            ) {
            (rtf * effective_load * power_limit_ratio).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let bus_id = self.electrical_bus_id();
        let crankcase_nominal_w =
            if env.grid.bus_energized(bus_id) && self.hvac.config.space_fraction > 0.0 {
                crankcase_power_w(
                    self.crankcase_rated_w,
                    self.crankcase_threshold_c,
                    self.crankcase_capacity_curve,
                    env.weather.outdoor_temp_c,
                    heating_rtf,
                    companion_compressor_rtf,
                )
            } else {
                0.0
            };
        let crankcase_w = crankcase_nominal_w * resistive_multiplier;
        electric_w += crankcase_w;

        // Heating-side latent gain.
        // During normal heating (no defrost) the outdoor coil condensate drains
        // outdoors — latent_gain_w = 0.0 is physically correct.
        // During reverse-cycle defrost with heating_shr < 1.0, residual moisture
        // on the indoor coil surface (from the brief period when it acted as an
        // evaporator) evaporates into supply air, producing a small positive
        // zone latent gain. EnergyPlus DX heating coils produce no latent output
        // in any mode (GitHub issue #7440); this model extends beyond EnergyPlus
        // to capture the small but non-zero defrost-recovery moisture effect.
        // OCHRE also uses SHR=1.0 for all heating (HVAC.py:458-462).
        if defrost_active
            && self.defrost_config.strategy == DefrostStrategy::ReverseCycle
            && self.heating_shr < 1.0
        {
            latent_gain_w = step_hp_capacity_w * (1.0 - self.heating_shr) * defrost_time_fraction;
        }

        // Water-loop circulation pump: runs whenever the GSHP or WSHP compressor is
        // active (heating or reverse-cycle defrost). Not scaled by effective_load
        // (duty cycle / load fraction) or ctrl_power_limit_w because residential
        // circulators are switched by the compressor contactor / flow switch and
        // run at rated power during the call — not modulated by PLR. This models
        // the pump as binary (on when hp_on, off otherwise). The consequence: at
        // part-load (effective_load < 1.0, e.g. compressor cycling at 50% PLR),
        // the compressor kW is scaled but the full pump kW is reported, so the
        // time-averaged pump energy is not scaled to match compressor PLR.
        let pump_w = if matches!(self.variant, HeaterVariant::Gshp | HeaterVariant::Wshp) && hp_on {
            hares_physics::pump::compute_ground_loop_pump_power_w(
                self.pump_loop_depth_m,
                self.pump_pipe_diameter_m,
                self.pump_flow_rate_m3_per_s,
                self.pump_efficiency,
                self.pump_motor_efficiency,
                self.pump_system_head_loss_m,
            )
            // The pump's real response evaluates the physical pump-motor
            // row (the sentinel or not: pf = 0.0 is reactive-only and must
            // never flatten it).
            * crate::hvac::reactive::secondary_motor_real_multiplier(
                &crate::hvac::reactive::LOOP_PUMP_ZIP,
                bus_voltage_pu,
            )
        } else {
            0.0
        };
        electric_w += pump_w;

        // The moment's assembled base: the reference-voltage draw of the
        // step's control composition. The limit's composition (shed the
        // on/off backup first, then cap the modulated side) is replayed on
        // the nominal components because this engine applies the limit to
        // the scaled draw; the pump is outside the limit and always
        // nominal. The uncapped replay is the components' pre-scaling sum.
        let pump_multiplier = crate::hvac::reactive::secondary_motor_real_multiplier(
            &crate::hvac::reactive::LOOP_PUMP_ZIP,
            bus_voltage_pu,
        );
        let hp_only_nominal_w = compressor_nominal_w
            + continuous_defrost_nominal_w
            + fan_nominal_w
            + pan_nominal_w
            + defrost_nominal_w;
        let total_nominal_w = hp_only_nominal_w + backup_nominal_w;
        let reference_electric_w = if self.ctrl_power_limit_w.is_finite()
            && total_nominal_w + fuel_nominal_w > self.ctrl_power_limit_w
        {
            if hp_only_nominal_w <= self.ctrl_power_limit_w {
                hp_only_nominal_w
            } else {
                self.ctrl_power_limit_w
            }
        } else {
            // The uncapped reference in the draw's own summation order, so
            // at the reference voltage it is the step's published draw
            // bitwise and the response is exactly 1.0.
            compressor_nominal_w
                + continuous_defrost_nominal_w
                + backup_nominal_w
                + fan_nominal_w
                + pan_nominal_w
                + defrost_nominal_w
        };
        let nominal_component_w =
            reference_electric_w + crankcase_nominal_w + pump_w / pump_multiplier;
        let nominal_draw_w = if nominal_component_w.is_finite() && nominal_component_w > 0.0 {
            Some(nominal_component_w)
        } else {
            None
        };
        let on_cycle_sensible_w = if self.hvac.dynamic_ducts_active() {
            let latent_fraction = if hp_on_control
                && defrost_active
                && self.defrost_config.strategy == DefrostStrategy::ReverseCycle
                && self.heating_shr < 1.0
            {
                (1.0 - self.heating_shr).max(0.0) * defrost_time_fraction
            } else {
                0.0
            };
            let hp_full_on_w = if hp_on_control {
                staged_capacity_w.min(capacity_ceiling).max(0.0)
            } else {
                0.0
            };
            let hp_full_sensible_w =
                hp_full_on_w * (1.0 - latent_fraction) * effective_load * power_limit_ratio;
            let fan_full_sensible_w = if plr > 0.0 {
                fan_power_w * effective_load * power_limit_ratio / plr
            } else {
                0.0
            };
            let continuous_full_w = if rtf > 0.0 {
                step_continuous_defrost_thermal_w / rtf
            } else {
                0.0
            };
            let resistance_w = if !hp_on_control && dynamic_plr_override.is_some() && plr > 0.0 {
                step_er_capacity_w / plr
            } else {
                step_er_capacity_w
            };
            hp_full_sensible_w + fan_full_sensible_w + continuous_full_w + resistance_w
        } else {
            0.0
        };

        Ok(HeaterStep {
            thermal_output_w,
            on_cycle_sensible_w,
            electric_w,
            compressor_w: compressor_w.max(0.0),
            fan_w: fan_w.max(0.0),
            backup_er_w: backup_er_w.max(0.0),
            pan_heater_w: step_pan_heater_w.max(0.0),
            hp_capacity_w: step_hp_capacity_w.max(0.0),
            er_capacity_w: (step_er_capacity_w + step_continuous_defrost_thermal_w).max(0.0),
            backup_thermal_w: step_backup_thermal_w.max(0.0),
            er_stages_on,
            defrost_active,
            defrost_time_fraction,
            defrost_extra_power_w,
            defrost_q_w,
            defrost_capacity_multiplier,
            fuel_w: fuel_w.max(0.0),
            cap_ratio,
            cap_ratio_raw,
            eir_ratio,
            latent_gain_w,
            pump_w: pump_w.max(0.0),
            crankcase_w: crankcase_w.max(0.0),
            nominal_draw_w,
        })
    }

    /// The current step's ER lockout decision, resolved purely from the step's
    /// base setpoint and zone temperature. Pure: advances neither the hard
    /// lockout clock nor the soft latch, so the non-committing Step 1c preview
    /// and the Step 1e delivery predicate read the same eligibility the
    /// committing `resolve_control` applies.
    fn er_lockout_decision(
        &self,
        base_setpoint: f64,
        zone_temp_c: f64,
        dt_s: f64,
    ) -> ErLockoutDecision {
        // OCHRE HVAC.py: ER hard lockout after a setpoint increase prevents
        // expensive resistance heating when the heat pump can handle the ramp.
        // Compare against the BASE setpoint only -- DR offset changes are
        // excluded. Skip the lockout on the very first call (`prev` is
        // NEG_INFINITY while uninitialized).
        let armed_s = if self.prev_base_setpoint.is_finite()
            && base_setpoint > self.prev_base_setpoint + 0.1
        {
            self.er_hard_lockout_time_s
        } else {
            self.er_lockout_remaining_s
        };
        // Check the lock before decrementing so that a 600 s lockout blocks
        // exactly 600/dt steps: on the step the lockout is set the check sees
        // the full timer, and the final decrement to 0 lands at the end of that
        // step.
        let allowed_by_hard_lockout = armed_s <= 0.0;
        let remaining_s = (armed_s - dt_s).max(0.0);

        // OCHRE HVAC.py: two-stage lockout -- after the hard lockout expires,
        // ER stays off while the zone temperature is still rising (the heat
        // pump is winning the load). A time-based safety release fires once the
        // soft lockout has been active for `er_soft_lockout_time_s`,
        // regardless of the trend; the soft time defaults to the hard
        // lockout's own value (OCHRE HVAC.py:1216), where the release fires the
        // step the hard lockout expires and the soft stage is inert.
        // OCHRE HVAC.py:1338: temp_indoor >= self.temp_indoor_prev (non-strict),
        // so a plateau after a setpoint increase keeps ER off.
        let zone_rising = self.prev_zone_temp_c.is_finite() && zone_temp_c >= self.prev_zone_temp_c;
        let soft_lockout_timeout = self.er_soft_lockout_time_s > 0.0
            && self.soft_lockout_elapsed_s >= self.er_soft_lockout_time_s;
        let (soft_lockout, soft_elapsed_s) = if !allowed_by_hard_lockout {
            // Hard lockout active; the soft latch mirrors it.
            (true, self.soft_lockout_elapsed_s + dt_s)
        } else if self.er_soft_lockout && zone_rising && !soft_lockout_timeout {
            // Hard lockout just expired; hold while the temperature rises and
            // the timeout has not been reached.
            (true, self.soft_lockout_elapsed_s + dt_s)
        } else if soft_lockout_timeout {
            // After a timeout release, keep the elapsed clock high to prevent
            // re-arming.
            (false, self.soft_lockout_elapsed_s)
        } else {
            (false, 0.0)
        };
        ErLockoutDecision {
            remaining_s,
            soft_lockout,
            soft_elapsed_s,
            allowed: allowed_by_hard_lockout && !soft_lockout,
        }
    }

    fn resolve_control(&mut self, env: &EnvironmentState) -> crate::Result<HeaterControl> {
        // The FSM's zone read failing returns before the cross-tier check
        // can run, so a recorded warning here means the check saw a
        // collision.
        let mode = self.hvac.update_mode(env)?;
        self.hvac.record_cross_tier_warning(&self.descriptor.name);
        let ideal_heating_call = self.use_ideal && self.ideal_capacity_w > f64::EPSILON;
        let gross_ideal_capacity_w = self.hvac.pre_dse_capacity_w(self.ideal_capacity_w);
        let heating_call = mode == ThermostatMode::Heating || ideal_heating_call;

        // Split base setpoint from DR offset so lockout detection is independent
        // of DR state: DR expiry raises the effective setpoint back to base but
        // must not trigger the ER hard lockout (which is reserved for actual
        // user/thermostat setpoint raises).
        let base_setpoint = self.hvac.effective_setpoints().heating_c;
        let setpoint = base_setpoint + self.dr_setpoint_offset_c;
        let zone = lookup_zone(env, self.hvac.config.served_zone()?)?;
        let dt_s = env.time_step_secs().max(0.0);

        let decision = self.er_lockout_decision(base_setpoint, zone.temperature_c, dt_s);

        #[cfg(feature = "observe")]
        {
            let zone_rising =
                self.prev_zone_temp_c.is_finite() && zone.temperature_c >= self.prev_zone_temp_c;
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.zone_rising,
                tk::ZONE_RISING,
                if zone_rising { 1.0 } else { 0.0 },
            );
            if self.er_soft_lockout && !decision.soft_lockout {
                let soft_lockout_timeout = self.er_soft_lockout_time_s > 0.0
                    && self.soft_lockout_elapsed_s >= self.er_soft_lockout_time_s;
                tracing::debug!(
                    release_cause = if soft_lockout_timeout {
                        "timeout"
                    } else {
                        "!zone_rising"
                    },
                    elapsed_s = self.soft_lockout_elapsed_s,
                    zone_temp_c = zone.temperature_c,
                    prev_zone_temp_c = self.prev_zone_temp_c,
                    "ER soft lockout released",
                );
            }
        }

        self.prev_base_setpoint = base_setpoint;
        self.er_lockout_remaining_s = decision.remaining_s;
        self.er_soft_lockout = decision.soft_lockout;
        self.soft_lockout_elapsed_s = decision.soft_elapsed_s;
        self.step_er_allowed_by_lockout = decision.allowed;
        self.prev_zone_temp_c = zone.temperature_c;

        if !heating_call || (ideal_heating_call && gross_ideal_capacity_w <= f64::EPSILON) {
            self.hvac.update_prev_zone_temp(None);
            return Ok(HeaterControl::off());
        }

        let hp_available = self.update_hp_availability(env.weather.outdoor_temp_c);
        let control = self.resolve_heating_staging(
            env,
            zone.temperature_c,
            setpoint,
            decision.allowed,
            hp_available,
        );
        self.hvac.update_prev_zone_temp(Some(zone.temperature_c));
        Ok(control)
    }

    /// The ideal-mode speed bracket and supplemental-resistance demand
    /// resolved from the current `ideal_capacity_w` and the step's
    /// already-evaluated availability and lockout state.
    ///
    /// Advances no ER lockout clock and does not touch `prev_base_setpoint`,
    /// `prev_zone_temp_c`, `er_soft_lockout`, `soft_lockout_elapsed_s`, or the
    /// speed-staging `prev_zone_temp_c`. Idempotent: `resolve_control` calls it
    /// for the committing pass, and `refresh_ideal_capacity_staging` calls it
    /// after a rare post-dispatch reconciliation. `er_allowed_by_lockout` is the
    /// caller's current-step lockout decision (hard lockout and soft latch
    /// combined) and `hp_available` its current-step availability read.
    fn resolve_heating_staging(
        &mut self,
        env: &EnvironmentState,
        zone_temp_c: f64,
        setpoint: f64,
        er_allowed_by_lockout: bool,
        hp_available: bool,
    ) -> HeaterControl {
        let ideal_heating_call = self.use_ideal && self.ideal_capacity_w > f64::EPSILON;
        let mut gross_ideal_capacity_w = self.hvac.pre_dse_capacity_w(self.ideal_capacity_w);
        let deadband = self.hvac.thermostat_fsm.thermostat.hysteresis_c.max(0.1);

        let is_discrete_speed_mode = self
            .hvac
            .config
            .speed_control_mode
            .is_discrete_multi_stage();
        let ideal_variable_speed_call = ideal_heating_call
            && gross_ideal_capacity_w > f64::EPSILON
            && self.hvac.config.speed_control_mode == SpeedControlMode::VariableSpeedIdeal;
        let discrete_ideal_call = ideal_heating_call
            && gross_ideal_capacity_w > f64::EPSILON
            && is_discrete_speed_mode
            && self.hvac.config.heating_capacities_w.len() > 1;
        let (speed, variable_speed_max_capacity_w, discrete_operating_point) =
            if ideal_variable_speed_call {
                // The solver's request chooses the variable-speed bracket against
                // current-condition capacities, making fractional curves and Stage
                // 0 PLF reachable (OCHRE DynamicHVAC.update_capacity). The maximum
                // also determines whether supplemental heat is needed.
                let source_temp_c = self.source_temp.compute(env);
                let (selection, max_capacity_w) = self.hvac.select_curve_corrected_bracket(
                    true,
                    gross_ideal_capacity_w,
                    zone_temp_c,
                    source_temp_c,
                    1.0,
                );
                (selection, Some(max_capacity_w), None)
            } else if discrete_ideal_call {
                let point = self.hp_available_operating_point(
                    env,
                    HpCurveSelection {
                        curve_capacity_w: 0.0,
                        stage_capacity_w: 0.0,
                        speed_index: 0,
                        speed_frac: 0.0,
                        zone_temp_c,
                        selected_plr: None,
                        discrete_ideal_bracket: true,
                    },
                    Some(gross_ideal_capacity_w),
                );
                let selection = SpeedSelection {
                    speed_index: point.speed_index,
                    speed_frac: point.speed_frac,
                    part_load_ratio: point.part_load_ratio,
                };
                (selection, None, Some(point))
            } else {
                // A call without an active solver request runs at full duty
                // through its staging rule.
                (
                    self.hvac
                        .select_speed_with_zone_temp(1.0, Some(zone_temp_c), true),
                    None,
                    None,
                )
            };

        // OCHRE HVAC.py aggressive lockout: ER off at or above er_lockout_temp_c (default 4.44°C).
        // EnergyPlus hard cap: ER off above max_oat_supplemental_c (default 21°C).
        // Both conditions must pass; in practice the OCHRE threshold is more restrictive
        // at default settings, but max_oat_supplemental_c is the hard safety ceiling.
        let er_allowed_by_temp = self.er_allowed_by_temp(env);
        let er_allowed_by_cycle = self.er_cycle_ready(env.current_time);

        if self.hvac.dynamic_ducts_active()
            && ideal_heating_call
            && gross_ideal_capacity_w > f64::EPSILON
        {
            let er_allowed = self.backup_capacity_w > 0.0
                && er_allowed_by_temp
                && er_allowed_by_cycle
                && er_allowed_by_lockout;
            let step_defrost = self.step_defrost(env, env.time_step_secs().max(0.0));
            let dynamic_speed = self.dynamic_heater_speed_selection(
                env,
                step_defrost,
                zone_temp_c,
                gross_ideal_capacity_w,
                speed,
                hp_available,
            );
            let dynamic_outcome = match self.resolve_dynamic_heater_ideal(
                env,
                step_defrost,
                DynamicHeaterStaging {
                    speed_index: dynamic_speed.speed_index,
                    speed_frac: dynamic_speed.speed_frac,
                    hp_allowed: hp_available,
                    er_allowed,
                },
                self.ideal_capacity_w,
            ) {
                Ok(outcome) => outcome,
                Err(err) => {
                    self.hvac.record_control_error(err);
                    return HeaterControl::off();
                }
            };
            match dynamic_outcome {
                Some(DynamicHeaterOutcome::Dynamic(decision)) => {
                    if decision.held_off || (!decision.hp_on && !decision.er_on) {
                        return HeaterControl::off();
                    }
                    return HeaterControl {
                        hp_on: decision.hp_on,
                        er_on: decision.er_on,
                        speed_index: dynamic_speed.speed_index,
                        speed_frac: dynamic_speed.speed_frac,
                        duty_cycle: decision.plr,
                    };
                }
                Some(DynamicHeaterOutcome::StaticFallback { served_fraction }) => {
                    gross_ideal_capacity_w = if served_fraction > 0.0 {
                        gross_ideal_capacity_w / served_fraction
                    } else {
                        0.0
                    };
                }
                None => {}
            }
        }

        // ER thermostat hysteresis band (matches OCHRE temp_turn_on / temp_turn_off).
        // Turn on:  zone <= setpoint - er_offset
        // Turn off: zone > er_turn_on + deadband
        let er_turn_on_c = self.er_turn_on_c(setpoint);
        let er_turn_off_c = self.er_turn_off_c(setpoint);
        let er_thermostat_call = self.er_thermostat_call(zone_temp_c, setpoint);

        let ideal_operating_point = if ideal_heating_call
            && hp_available
            && gross_ideal_capacity_w > f64::EPSILON
        {
            if let Some(point) = discrete_operating_point {
                Some(point)
            } else {
                let curve_capacity_w = if let Some(max_capacity_w) = variable_speed_max_capacity_w {
                    max_capacity_w
                } else {
                    self.stage_curve_corrected_capacity_w(
                        env,
                        zone_temp_c,
                        speed.speed_index,
                        speed.speed_frac,
                    )
                };
                Some(self.hp_available_operating_point(
                    env,
                    HpCurveSelection {
                        curve_capacity_w,
                        stage_capacity_w:
                            self.stage_nominal_capacity_w(speed.speed_index, speed.speed_frac),
                        speed_index: speed.speed_index,
                        speed_frac: speed.speed_frac,
                        zone_temp_c,
                        selected_plr: variable_speed_max_capacity_w.map(|_| speed.part_load_ratio),
                        discrete_ideal_bracket: false,
                    },
                    Some(gross_ideal_capacity_w),
                ))
            }
        } else {
            None
        };
        let hp_on = hp_available
            && speed.part_load_ratio > 0.0
            && ideal_operating_point
                .as_ref()
                .is_none_or(|point| point.part_load_ratio > 0.0);
        // The branch entry stays on the raw request so a zero-DSE request does
        // not fall through to the thermostat ER call; the capacity comparisons
        // use the inverted demand so the backup engages on the pre-DSE load.
        let er_demand = if ideal_heating_call {
            if hp_available {
                if let Some(point) = ideal_operating_point.as_ref() {
                    let fan_heat_w = point.discrete.map_or(0.0, |bracket| bracket.fan_power_w);
                    let available_heat_w = point.capacity_w
                        + fan_heat_w
                        + self.step_defrost_delivery(point).zone_heat_w;
                    gross_ideal_capacity_w > available_heat_w
                } else {
                    gross_ideal_capacity_w > f64::EPSILON
                }
            } else {
                gross_ideal_capacity_w > f64::EPSILON
            }
        } else {
            er_thermostat_call
        };
        let er_on = self.backup_capacity_w > 0.0
            && er_allowed_by_temp
            && er_allowed_by_cycle
            && er_allowed_by_lockout
            && er_demand;

        if ashp_control_trace_enabled() && matches!(self.variant, HeaterVariant::Ashp) {
            eprintln!(
                "[ASHP-CTL] t={} mode={:?} z={:.4} sp={:.4} deadband={:.4} hp_lockout={:.4} er_offset={:.4} er_turn_on={:.4} er_turn_off={:.4} hp_avail={} er_temp_ok={} er_cycle_ok={} er_lockout_ok={} er_call={} hp_on={} er_on={} speed_mode={:?} speed_idx={} duty={:.4}",
                env.current_time,
                self.hvac.thermostat_fsm.mode,
                zone_temp_c,
                setpoint,
                deadband,
                self.hp_lockout_temp_c,
                self.er_setpoint_offset_c,
                er_turn_on_c,
                er_turn_off_c,
                hp_available,
                er_allowed_by_temp,
                er_allowed_by_cycle,
                er_allowed_by_lockout,
                er_thermostat_call,
                hp_on,
                er_on,
                self.hvac.config.speed_control_mode,
                speed.speed_index,
                speed.part_load_ratio,
            );
        }

        HeaterControl {
            hp_on,
            er_on,
            speed_index: speed.speed_index,
            speed_frac: speed.speed_frac,
            duty_cycle: speed.part_load_ratio,
        }
    }

    fn update_hp_availability(&mut self, outdoor_temp_c: f64) -> bool {
        self.hp_available = self.hp_available_at(outdoor_temp_c);
        self.hp_available
    }

    /// Whether the compressor is available at `outdoor_temp_c`, using the
    /// previous step's availability as hysteresis memory. Pure: reads `&self`,
    /// mutates nothing, so the Step 1c preview and the delivery predicate share
    /// [`Self::update_hp_availability`]'s decision without committing it.
    fn hp_available_at(&self, outdoor_temp_c: f64) -> bool {
        if self.hp_available {
            outdoor_temp_c >= self.hp_lockout_temp_c - self.hp_lockout_hysteresis_c
        } else {
            outdoor_temp_c >= self.hp_lockout_temp_c
        }
    }

    /// Whether the outdoor temperature permits the backup resistance elements
    /// (the OCHRE aggressive lockout and the EnergyPlus hard cap). Pure.
    fn er_allowed_by_temp(&self, env: &EnvironmentState) -> bool {
        env.weather.outdoor_temp_c < self.er_lockout_temp_c
            && env.weather.outdoor_temp_c <= self.max_oat_supplemental_c
    }

    /// The ER thermostat's turn-on threshold for a setpoint. Pure.
    fn er_turn_on_c(&self, setpoint: f64) -> f64 {
        setpoint - self.er_setpoint_offset_c
    }

    /// The ER thermostat's turn-off threshold for a setpoint. Pure.
    fn er_turn_off_c(&self, setpoint: f64) -> f64 {
        self.er_turn_on_c(setpoint) + self.hvac.thermostat_fsm.thermostat.hysteresis_c
    }

    /// The ER thermostat hysteresis call for the given zone temperature and
    /// setpoint. Pure.
    fn er_thermostat_call(&self, zone_temp_c: f64, setpoint: f64) -> bool {
        if self.er_was_on {
            zone_temp_c <= self.er_turn_off_c(setpoint)
        } else {
            zone_temp_c <= self.er_turn_on_c(setpoint)
        }
    }

    /// Whether the backup resistance elements are eligible this step, excluding
    /// the demand term: configured capacity, outdoor-temperature ceiling,
    /// min-cycle-off timer, and the caller's current-step lockout decision
    /// (hard lockout and soft latch combined). Pure.
    fn er_eligible(&self, env: &EnvironmentState, er_allowed_by_lockout: bool) -> bool {
        self.backup_capacity_w > 0.0
            && self.er_allowed_by_temp(env)
            && self.er_cycle_ready(env.current_time)
            && er_allowed_by_lockout
    }

    /// The load multipliers `step` applies to the compressor and fan. The
    /// backup elements are on/off and deliberately unscaled. Pure.
    fn compressor_load_fraction(&self) -> f64 {
        self.ctrl_duty_cycle * self.ctrl_load_fraction * self.dr_load_fraction * self.dr_duty_cycle
    }

    /// Whether the compressor-side output survives the external capacity,
    /// load, and power-limit controls. Pure.
    fn compressor_delivers(&self) -> bool {
        self.hvac.control.max_capacity_fraction > 0.0
            && self.compressor_load_fraction() > 0.0
            && self.ctrl_power_limit_w > 0.0
    }

    /// The bus-voltage real-power responses `compute_step` applies before its
    /// control composition: the compressor motor's deep-sag row, the indoor
    /// fan motor's own row, and the resistive sub-components' `P = V^2/R`
    /// share. Pure, so the committing step and the delivery predicate apply
    /// the same voltage response.
    fn voltage_response_multipliers(&self, env: &EnvironmentState) -> (f64, f64, f64) {
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let motor_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        // The fan's real response evaluates the physical fan-motor row (the
        // sentinel or not: pf = 0.0 is reactive-only and must never flatten
        // it); the sentinel-substituted `fan_zip` row is the reactive sum's
        // surface only.
        let fan_multiplier = crate::hvac::reactive::secondary_motor_real_multiplier(
            &crate::hvac::reactive::FAN_MOTOR_ZIP,
            bus_voltage_pu,
        );
        let v_norm = bus_voltage_pu / self.zip.v0;
        (motor_multiplier, fan_multiplier, v_norm * v_norm)
    }

    /// The nominal (curve-uncorrected) capacity of one staged selection, the
    /// capacity `compute_step` sizes the indoor airflow from. Pure.
    fn stage_nominal_capacity_w(&self, speed_index: usize, speed_frac: f64) -> f64 {
        if matches!(
            self.hvac.config.speed_control_mode,
            SpeedControlMode::MultiSpeedInterpolated | SpeedControlMode::VariableSpeedIdeal
        ) {
            self.hvac.interpolated_capacity(
                &self.hvac.config.heating_capacities_w,
                speed_index,
                speed_frac,
            )
        } else {
            HvacEquipment::capacity_at_stage(&self.hvac.config.heating_capacities_w, speed_index)
        }
    }

    /// `resolve_heating_staging`'s non-variable curve-corrected capacity input
    /// to `hp_available_operating_point`. Pure.
    fn stage_curve_corrected_capacity_w(
        &self,
        env: &EnvironmentState,
        zone_temp_c: f64,
        speed_index: usize,
        speed_frac: f64,
    ) -> f64 {
        let stage_cap = self.stage_nominal_capacity_w(speed_index, speed_frac);
        let cap_eval = self.hvac.interpolated_biquadratic(
            speed_index * 2,
            self.hvac.curve_interpolation_frac(speed_frac),
            self.hvac.config.heating_capacities_w.len().max(1),
            zone_temp_c,
            self.source_temp.compute(env),
            1.0,
        );
        (stage_cap * cap_eval.flow_adjusted).max(0.0)
    }

    /// The maximum curve-corrected heating capacity at current conditions.
    /// `hp_available_operating_point` applies defrost, startup degradation, and
    /// the external capacity limit to this ceiling. Pure.
    fn heating_capacity_ceiling_w(&self, env: &EnvironmentState, zone_temp_c: f64) -> f64 {
        let source_temp_c = self.source_temp.compute(env);
        let (corrected, num_speeds) =
            self.hvac
                .curve_corrected_ladder(true, zone_temp_c, source_temp_c, 1.0);
        num_speeds
            .checked_sub(1)
            .map(|top| corrected[top])
            .unwrap_or(0.0)
    }

    /// The power limit's ER-first rule: the on/off backup element is shed
    /// whenever the step's total electric draw exceeds the cap. Shared by the
    /// committing `compute_step` composition and the delivery predicate so
    /// both shed on the same boundary.
    fn power_limit_sheds_backup(&self, total_electric_w: f64) -> bool {
        self.ctrl_power_limit_w.is_finite() && total_electric_w > self.ctrl_power_limit_w
    }

    /// Whether the backup heat source is a combustion fuel rather than an
    /// electric resistance element.
    fn backup_is_fuel(&self) -> bool {
        matches!(
            self.backup_fuel_type,
            Some(
                FuelType::Gas
                    | FuelType::Propane
                    | FuelType::Oil
                    | FuelType::Wood
                    | FuelType::Coal
                    | FuelType::WoodPellet
            )
        )
    }

    /// Whether the on/off backup element survives the power limit for a
    /// backup thermal request. Applies the bus-voltage responses the
    /// committing `compute_step` applies (the resistive element's `P = V^2/R`
    /// share and the fan motor's own row) before the ER-first shedding rule,
    /// so both shed on the same boundary. `fan_heat_w` is the indoor fan's
    /// pre-control heat; its electric draw carries the same load multiplier as
    /// the thermal step. Defrost and pan-heater components carry their own
    /// responses, and combustion backup is not scaled by bus voltage. Pure.
    fn backup_survives_power_limit(
        &self,
        env: &EnvironmentState,
        backup_thermal_w: f64,
        fan_heat_w: f64,
        defrost: StepDefrostDelivery,
    ) -> bool {
        let (motor_multiplier, fan_multiplier, resistive_multiplier) =
            self.voltage_response_multipliers(env);
        let backup_multiplier = if self.backup_is_fuel() {
            1.0
        } else {
            resistive_multiplier
        };
        let backup_input_w = backup_thermal_w.max(0.0).min(self.backup_capacity_w)
            * self.backup_eir
            * backup_multiplier;
        let fan_electric_w = fan_heat_w.max(0.0) * self.compressor_load_fraction() * fan_multiplier;
        let defrost_electric_w =
            defrost.motor_electric_w * self.compressor_load_fraction() * motor_multiplier
                + defrost.continuous_resistive_electric_w
                    * self.compressor_load_fraction()
                    * resistive_multiplier
                + defrost.resistive_electric_w * resistive_multiplier;
        let pan_electric_w = if matches!(self.variant, HeaterVariant::Minisplit)
            && env.grid.bus_energized(self.electrical_bus_id())
            && env.weather.outdoor_temp_c < self.pan_heater_temp_c
            && self.hvac.config.space_fraction > 0.0
        {
            self.pan_heater_w * self.compressor_load_fraction() * resistive_multiplier
        } else {
            0.0
        };
        !self.power_limit_sheds_backup(
            backup_input_w + fan_electric_w + defrost_electric_w + pan_electric_w,
        )
    }

    /// Whether the backup composition survives intact, or blower heat remains
    /// after the power limit sheds the on/off backup element. Once backup is
    /// removed, a positive post-load, post-voltage blower draw either fits the
    /// remaining cap or is scaled proportionally to it, so it still delivers
    /// positive heat.
    fn backup_or_fan_heat_survives_power_limit(
        &self,
        env: &EnvironmentState,
        backup_thermal_w: f64,
        fan_heat_w: f64,
        defrost: StepDefrostDelivery,
    ) -> bool {
        if self.backup_survives_power_limit(env, backup_thermal_w, fan_heat_w, defrost) {
            return true;
        }
        let (_, fan_multiplier, _) = self.voltage_response_multipliers(env);
        fan_heat_w > 0.0
            && self.compressor_load_fraction() > 0.0
            && self.ctrl_power_limit_w > 0.0
            && fan_multiplier > 0.0
    }

    /// The indoor fan's electric draw (equal to its delivered heat) for a
    /// nominal stage capacity, matching `compute_step`'s fan composition.
    fn staged_indoor_fan_power_w(&self, stage_capacity_w: f64) -> f64 {
        let airflow_m3_s = self.hvac.airflow_m3_s_for_capacity_w(stage_capacity_w);
        self.hvac.fan_power_w(airflow_m3_s)
    }

    /// The indoor fan's electric draw (equal to its delivered heat) at the
    /// lowest stage's nominal capacity, used to tell whether the unit has a
    /// fan that can still deliver heat when the coil curve clamps to zero.
    fn full_indoor_fan_power_w(&self) -> f64 {
        let stage_capacity_w = self.stage_nominal_capacity_w(0, 0.0);
        self.staged_indoor_fan_power_w(stage_capacity_w)
    }

    /// The full primary heating design capacity the ER-only blower runs at,
    /// falling back to the selected stage when the ladder is empty.
    fn er_only_fan_capacity_w(&self, stage_capacity_w: f64) -> f64 {
        self.hvac
            .config
            .heating_capacities_w
            .iter()
            .copied()
            .reduce(f64::max)
            .unwrap_or(stage_capacity_w)
    }

    /// The indoor fan's electric draw in the compressor-off (ER-only) branch,
    /// where the fan follows the delivered backup load at the full primary
    /// heating design airflow and scales by `plr`. Mirrors the `compute_step`
    /// fan composition for that case.
    fn er_only_fan_draw_w(&self, plr: f64, stage_capacity_w: f64) -> f64 {
        self.staged_indoor_fan_power_w(self.er_only_fan_capacity_w(stage_capacity_w))
            * plr.clamp(0.0, 1.0)
    }

    /// The part-load ratio an ideal ER-only request maps to against the rated
    /// backup capacity.
    fn ideal_er_fan_plr(&self, requested_w: f64) -> f64 {
        if self.backup_capacity_w > 0.0 {
            (requested_w / self.backup_capacity_w).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Whether the step delivers any heat for the given ideal request (the
    /// armed request for the pre-solve thermostat path), reusing the committing
    /// pass's availability and ER eligibility. The backup elements are exempt
    /// from the load multipliers, so a zero load fraction still delivers ER
    /// heat. Pure: reads `&self`, the environment, and the zone temperature.
    fn heating_delivers(
        &self,
        env: &EnvironmentState,
        zone_temp_c: f64,
        setpoint: f64,
        requested_w: f64,
    ) -> bool {
        let mut static_fallback_fraction = None;
        if self.hvac.dynamic_ducts_active() && self.use_ideal && requested_w > f64::EPSILON {
            let hp_available = self.hp_available_at(env.weather.outdoor_temp_c);
            let er_allowed = self.er_eligible(env, self.step_er_allowed_by_lockout);
            let fallback_speed =
                self.hvac
                    .speed_selection_with_zone_temp(1.0, Some(zone_temp_c), true);
            let step_defrost = self.step_defrost(env, env.time_step_secs().max(0.0));
            let speed = self.dynamic_heater_speed_selection(
                env,
                step_defrost,
                zone_temp_c,
                requested_w,
                fallback_speed,
                hp_available,
            );
            let inputs = self.dynamic_heater_inputs(
                env,
                step_defrost,
                speed.speed_index,
                speed.speed_frac,
                hp_available && self.compressor_delivers(),
                er_allowed,
            );
            match self
                .hvac
                .resolve_dynamic_duct_at_capacity(env, inputs.fan_capacity_w)
            {
                Ok(resolution @ DynamicDuctResolution::Dynamic { .. }) => {
                    return self.dynamic_heating_delivers(
                        env,
                        requested_w,
                        &resolution,
                        inputs,
                        step_defrost,
                    );
                }
                Ok(DynamicDuctResolution::StaticFallback {
                    served_fraction, ..
                }) => static_fallback_fraction = Some(served_fraction),
                Err(_) => return false,
            }
        }
        let gross_requested_w = if let Some(served_fraction) = static_fallback_fraction {
            if served_fraction > 0.0 {
                requested_w / served_fraction
            } else {
                0.0
            }
        } else {
            self.hvac.pre_dse_capacity_w(requested_w)
        };
        let hp_available = self.hp_available_at(env.weather.outdoor_temp_c);
        // Heat-pump heating runs the unified ideal path at every timestep, so a
        // compressor call always carries a duty.
        let compressor_has_duty = true;
        let is_discrete_speed_mode = self
            .hvac
            .config
            .speed_control_mode
            .is_discrete_multi_stage();
        let ideal_variable_speed_call = self.use_ideal
            && gross_requested_w > f64::EPSILON
            && self.hvac.config.speed_control_mode == SpeedControlMode::VariableSpeedIdeal;
        let discrete_ideal_call = self.use_ideal
            && requested_w > f64::EPSILON
            && is_discrete_speed_mode
            && self.hvac.config.heating_capacities_w.len() > 1;
        let selection = if ideal_variable_speed_call {
            let source_temp_c = self.source_temp.compute(env);
            let (selection, ceiling) = self.hvac.curve_corrected_selection(
                true,
                gross_requested_w,
                zone_temp_c,
                source_temp_c,
                1.0,
            );
            HpCurveSelection {
                curve_capacity_w: ceiling,
                stage_capacity_w: self
                    .stage_nominal_capacity_w(selection.speed_index, selection.speed_frac),
                speed_index: selection.speed_index,
                speed_frac: selection.speed_frac,
                zone_temp_c,
                selected_plr: Some(selection.part_load_ratio),
                discrete_ideal_bracket: false,
            }
        } else if discrete_ideal_call {
            HpCurveSelection {
                curve_capacity_w: 0.0,
                stage_capacity_w: 0.0,
                speed_index: 0,
                speed_frac: 0.0,
                zone_temp_c,
                selected_plr: None,
                discrete_ideal_bracket: true,
            }
        } else {
            let selection = self
                .hvac
                .speed_selection_with_zone_temp(1.0, Some(zone_temp_c), true);
            HpCurveSelection {
                curve_capacity_w: self.stage_curve_corrected_capacity_w(
                    env,
                    zone_temp_c,
                    selection.speed_index,
                    selection.speed_frac,
                ),
                stage_capacity_w: self
                    .stage_nominal_capacity_w(selection.speed_index, selection.speed_frac),
                speed_index: selection.speed_index,
                speed_frac: selection.speed_frac,
                zone_temp_c,
                selected_plr: None,
                discrete_ideal_bracket: false,
            }
        };
        // Non-variable ideal staging keeps the compressor call latched even
        // when the coil curve clamps to zero, so its fan heat is still real
        // delivery. Variable-speed staging releases a wholly zero-capacity
        // ladder, but a running bracket's fan heat survives reverse-cycle
        // defrost even though the coil heat is zero.
        let ideal_request_w =
            (self.use_ideal && requested_w > f64::EPSILON).then_some(gross_requested_w);
        let operating_point = self.hp_available_operating_point(env, selection, ideal_request_w);
        let available_capacity_w = operating_point.capacity_w;
        let defrost = if hp_available && compressor_has_duty {
            self.step_defrost_delivery(&operating_point)
        } else {
            StepDefrostDelivery::default()
        };
        let discrete_fan_power_w = operating_point
            .discrete
            .map_or(0.0, |bracket| bracket.fan_power_w);
        let selected_stage_capacity_w = if discrete_ideal_call {
            self.stage_nominal_capacity_w(operating_point.speed_index, operating_point.speed_frac)
        } else {
            selection.stage_capacity_w
        };
        let fan_delivers = if discrete_ideal_call {
            discrete_fan_power_w > 0.0
        } else {
            self.full_indoor_fan_power_w() > 0.0
                && (selection.curve_capacity_w > 0.0
                    || self.hvac.config.speed_control_mode != SpeedControlMode::VariableSpeedIdeal)
        };
        let reverse_cycle_defrost = self.defrost_config.strategy == DefrostStrategy::ReverseCycle
            && operating_point
                .defrost
                .is_some_and(|step| step.discrete_defrosting);
        let coil_delivers = available_capacity_w > 0.0 && !reverse_cycle_defrost;
        if hp_available
            && (coil_delivers || fan_delivers)
            && compressor_has_duty
            && self.compressor_delivers()
        {
            return true;
        }
        let defrost_zone_heat_delivers = defrost.zone_heat_w > 0.0
            && (operating_point
                .defrost
                .is_some_and(|step| step.discrete_defrosting)
                || self.compressor_load_fraction() > 0.0);
        if defrost_zone_heat_delivers
            && hp_available
            && compressor_has_duty
            && self.ctrl_power_limit_w > 0.0
        {
            return true;
        }
        if self.ctrl_power_limit_w <= 0.0 || !self.er_eligible(env, self.step_er_allowed_by_lockout)
        {
            return false;
        }
        // The backup elements are on/off and unscaled, so the load multipliers
        // never suppress them; only their demand term and the power limit can.
        // In ideal mode the request drives the demand above the committed
        // bracket's compressor capacity; otherwise the ER thermostat does.
        // A ducted ideal request is inverted before the compressor and
        // residual comparisons so the interlock agrees with the committing
        // pass; a zero-DSE request inverts to zero and falls to `false` below.
        // An ideal unit with no arrived request keeps its thermostat ER call.
        if self.use_ideal && requested_w > f64::EPSILON {
            // The shared helper evaluated delivery at this request, including
            // startup degradation and the external capacity limit.
            let compressor_capacity_w = available_capacity_w;
            if hp_available && gross_requested_w <= compressor_capacity_w {
                return false;
            }
            // `compute_step` fills the request's residual above the compressor's
            // delivered heat (its capacity capped by the external limit) and the
            // indoor fan heat, clamped to the rated backup capacity. The fan
            // runs at full part-load while the compressor carries the request,
            // and follows the delivered backup load when the compressor is
            // unavailable.
            let (compressor_delivered_w, fan_heat_w) = if hp_available {
                let fan_heat_w = if discrete_ideal_call {
                    discrete_fan_power_w
                } else {
                    self.staged_indoor_fan_power_w(selection.stage_capacity_w)
                        * operating_point.part_load_ratio
                };
                (compressor_capacity_w, fan_heat_w)
            } else {
                (
                    0.0,
                    self.er_only_fan_draw_w(
                        self.ideal_er_fan_plr(gross_requested_w),
                        selected_stage_capacity_w,
                    ),
                )
            };
            let backup_request_w =
                (gross_requested_w - compressor_delivered_w - fan_heat_w - defrost.zone_heat_w)
                    .max(0.0)
                    .min(self.backup_capacity_w);
            return backup_request_w > 0.0
                && self.backup_or_fan_heat_survives_power_limit(
                    env,
                    backup_request_w,
                    fan_heat_w,
                    defrost,
                );
        }
        self.er_thermostat_call(zone_temp_c, setpoint)
            && self.backup_or_fan_heat_survives_power_limit(
                env,
                self.backup_capacity_w,
                self.er_only_fan_draw_w(
                    selection.selected_plr.unwrap_or(1.0),
                    selection.stage_capacity_w,
                ),
                defrost,
            )
    }

    fn forced_mode_has_call(&self, forced_mode: OperatingMode) -> bool {
        let control = self.forced_control(forced_mode);
        control.hp_on || control.er_on
    }

    fn forced_mode_delivers(
        &self,
        env: &EnvironmentState,
        forced_mode: OperatingMode,
        requested_w: f64,
    ) -> bool {
        let control = self.forced_control(forced_mode);
        // A zero or wrong-sign request (arrived or not) does not size a forced
        // call: forced control uses the full-duty fallback. A positive solved
        // request is the only case inverted through the ideal operating point.
        let has_ideal_request = self.use_ideal && requested_w > f64::EPSILON;
        let mut static_fallback_fraction = None;
        if self.hvac.dynamic_ducts_active() {
            if has_ideal_request {
                let step_defrost = self.step_defrost(env, env.time_step_secs().max(0.0));
                let inputs = self.dynamic_heater_inputs(
                    env,
                    step_defrost,
                    control.speed_index,
                    control.speed_frac,
                    control.hp_on,
                    control.er_on,
                );
                match self
                    .hvac
                    .resolve_dynamic_duct_at_capacity(env, inputs.fan_capacity_w)
                {
                    Ok(resolution @ DynamicDuctResolution::Dynamic { .. }) => {
                        let decision = match self.solve_dynamic_heater_decision(
                            &resolution,
                            inputs,
                            requested_w,
                        ) {
                            Ok(decision) => decision,
                            Err(_) => return false,
                        };
                        return self.dynamic_decision_delivers(
                            env,
                            &resolution,
                            inputs,
                            step_defrost,
                            decision,
                        );
                    }
                    Ok(DynamicDuctResolution::StaticFallback {
                        served_fraction, ..
                    }) => static_fallback_fraction = Some(served_fraction),
                    Err(_) => return false,
                }
            } else {
                if let Some(delivers) = self.dynamic_projected_control_delivers(
                    env,
                    DynamicHeaterDecision {
                        hp_on: control.hp_on,
                        er_on: control.er_on,
                        plr: control.duty_cycle,
                        er_thermal_w: if control.er_on {
                            self.backup_capacity_w
                        } else {
                            0.0
                        },
                        held_off: false,
                    },
                    control.speed_index,
                    control.speed_frac,
                ) {
                    return delivers;
                }
            }
        }
        let gross_requested_w = if let Some(served_fraction) = static_fallback_fraction {
            if served_fraction > 0.0 {
                requested_w / served_fraction
            } else {
                0.0
            }
        } else {
            self.hvac.pre_dse_capacity_w(requested_w)
        };
        // Mirror the step's compressor gate: a zero external capacity ceiling
        // turns the compressor off while the backup path and blower remain.
        let effective_hp_on = control.hp_on && self.hvac.control.max_capacity_fraction > 0.0;
        let stage_capacity_w = self.stage_nominal_capacity_w(control.speed_index, 0.0);
        let compressor_operating_point = if effective_hp_on {
            let Ok(zone_id) = self.hvac.config.served_zone() else {
                return false;
            };
            let Ok(zone) = lookup_zone(env, zone_id) else {
                return false;
            };
            let ceiling_w = self.heating_capacity_ceiling_w(env, zone.temperature_c);
            Some(
                self.hp_available_operating_point(
                    env,
                    HpCurveSelection {
                        curve_capacity_w: ceiling_w,
                        stage_capacity_w,
                        speed_index: control.speed_index,
                        speed_frac: 0.0,
                        zone_temp_c: zone.temperature_c,
                        selected_plr: (self.hvac.config.speed_control_mode
                            == SpeedControlMode::VariableSpeedIdeal)
                            .then_some(control.duty_cycle),
                        discrete_ideal_bracket: false,
                    },
                    has_ideal_request.then_some(gross_requested_w),
                ),
            )
        } else {
            None
        };
        let compressor_ceiling_w = compressor_operating_point.map(|point| point.capacity_w);
        let reverse_cycle_defrost = self.defrost_config.strategy == DefrostStrategy::ReverseCycle
            && compressor_operating_point
                .and_then(|point| point.defrost)
                .is_some_and(|step| step.discrete_defrosting);
        let forced_coil_delivers = compressor_ceiling_w.is_some_and(|capacity_w| capacity_w > 0.0)
            && !reverse_cycle_defrost;
        let forced_fan_delivers = effective_hp_on && self.full_indoor_fan_power_w() > 0.0;
        if (forced_coil_delivers || forced_fan_delivers) && self.compressor_delivers() {
            return true;
        }
        let defrost = if effective_hp_on {
            compressor_operating_point
                .as_ref()
                .map_or_else(StepDefrostDelivery::default, |point| {
                    self.step_defrost_delivery(point)
                })
        } else {
            StepDefrostDelivery::default()
        };
        let defrost_zone_heat_delivers = defrost.zone_heat_w > 0.0
            && (compressor_operating_point
                .and_then(|point| point.defrost)
                .is_some_and(|step| step.discrete_defrosting)
                || self.compressor_load_fraction() > 0.0);
        if effective_hp_on && defrost_zone_heat_delivers && self.ctrl_power_limit_w > 0.0 {
            return true;
        }
        if !control.er_on {
            return false;
        }
        let mut backup_request_w = if has_ideal_request {
            gross_requested_w
        } else {
            self.backup_capacity_w
        };
        let fan_heat_w = if effective_hp_on {
            let compressor_fan_heat_w = self.staged_indoor_fan_power_w(stage_capacity_w)
                * compressor_operating_point.map_or(0.0, |point| point.part_load_ratio);
            if has_ideal_request {
                // With the compressor fully curtailed, only the residual above
                // its available capacity reaches the unscaled backup element.
                let Some(compressor_ceiling_w) = compressor_ceiling_w else {
                    return false;
                };
                if gross_requested_w <= compressor_ceiling_w {
                    return false;
                }
                // ER residual is composed before load scaling, so the operating
                // point's fan heat reduces backup demand even when the compressor
                // is curtailed.
                backup_request_w = (gross_requested_w
                    - compressor_ceiling_w
                    - compressor_fan_heat_w
                    - defrost.zone_heat_w)
                    .max(0.0);
            }
            compressor_fan_heat_w
        } else {
            // The step leaves the compressor off, derives the blower PLR
            // against the backup capacity, and keeps the effective fan stage.
            let er_fan_plr = if has_ideal_request {
                self.ideal_part_load_ratio(
                    gross_requested_w,
                    self.backup_capacity_w,
                    0.0,
                    stage_capacity_w,
                    control.speed_index,
                )
            } else {
                control.duty_cycle
            };
            let fan_stage_capacity_w = if control.hp_on {
                stage_capacity_w
            } else {
                self.er_only_fan_capacity_w(stage_capacity_w)
            };
            let fan_heat_w = self.staged_indoor_fan_power_w(fan_stage_capacity_w) * er_fan_plr;
            if has_ideal_request {
                backup_request_w = (gross_requested_w - fan_heat_w - defrost.zone_heat_w).max(0.0);
            }
            fan_heat_w
        };
        backup_request_w > 0.0
            && self.backup_or_fan_heat_survives_power_limit(
                env,
                backup_request_w,
                fan_heat_w,
                defrost,
            )
    }

    fn forced_control(&self, forced_mode: OperatingMode) -> HeaterControl {
        if !self.hvac.has_served_zone_delivery() {
            return HeaterControl::off();
        }
        match forced_mode {
            OperatingMode::HeatingHP => HeaterControl {
                hp_on: true,
                er_on: false,
                speed_index: self.max_heating_speed_index(),
                speed_frac: 0.0,
                duty_cycle: 1.0,
            },
            OperatingMode::HeatingER => HeaterControl {
                hp_on: false,
                er_on: self.backup_capacity_w > 0.0,
                speed_index: 0,
                speed_frac: 0.0,
                duty_cycle: 1.0,
            },
            // A generic heating call (including the safety monitor's freeze
            // protection override) runs the compressor and engages backup
            // whenever backup capacity is configured.
            OperatingMode::Heating | OperatingMode::HeatingHPAndER => HeaterControl {
                hp_on: true,
                er_on: self.backup_capacity_w > 0.0,
                speed_index: self.max_heating_speed_index(),
                speed_frac: 0.0,
                duty_cycle: 1.0,
            },
            OperatingMode::Off
            | OperatingMode::Cooling
            | OperatingMode::Defrost
            | OperatingMode::Standby
            | OperatingMode::Charging
            | OperatingMode::Discharging
            | OperatingMode::HeatPumpWH
            | OperatingMode::BackupElement
            | OperatingMode::On => HeaterControl::off(),
        }
    }

    fn max_heating_speed_index(&self) -> usize {
        self.hvac
            .config
            .heating_capacities_w
            .len()
            .saturating_sub(1)
    }

    fn er_cycle_ready(&self, now: DateTime<FixedOffset>) -> bool {
        let Some(last_off) = self.last_er_off_at else {
            return true;
        };
        let elapsed_s = (now - last_off).num_milliseconds().max(0) as f64 / 1000.0;
        elapsed_s >= self.min_er_cycle_time_s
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
                self.dr_setpoint_offset_c = -1.0;
                self.dr_duty_cycle = 1.0;
                self.dr_load_fraction = 1.0;
            }
            DRLevel::High => {
                self.dr_setpoint_offset_c = -2.0;
                self.dr_duty_cycle = 1.0;
                self.dr_load_fraction = 0.8;
            }
            DRLevel::Critical => {
                self.dr_setpoint_offset_c = -3.0;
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

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &HeaterState {
                mode: self.hvac.thermostat_fsm.mode,
                duty_cycle: self.hvac.runtime.duty_cycle,
                last_mode_switch_at: self.hvac.thermostat_fsm.last_mode_switch_at,
                mode_start_at: self.hvac.thermostat_fsm.mode_start_at,
                runtime_setpoints: self.hvac.thermostat_fsm.runtime_setpoints,
                operating_mode: self.operating_mode,
                run_time_s: self.run_time_s,
                cycle_on_steps: self.cycle_on_steps,
                cycle_off_steps: self.cycle_off_steps,
                defrost_active: self.defrost_active,
                defrost_time_fraction: self.defrost_time_fraction,
                defrost_accumulator_s: self.defrost_accumulator_s,
                defrost_cycle_tracker: self.defrost_cycle_tracker.clone(),
                pan_heater_on: self.pan_heater_on,
                last_er_off_at: self.last_er_off_at,
                plf_state: self.hvac.runtime.plf_state,
                last_speed_index: self.hvac.runtime.last_speed_index,
                last_speed_frac: self.hvac.runtime.last_speed_frac,
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                last_nominal_draw_w: self.last_nominal_draw_w,
                thermal_output_w: self.telemetry.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                speed_index: self.telemetry.get(tk::SPEED_INDEX).unwrap_or(0.0),
                prev_base_setpoint: self.prev_base_setpoint,
                er_lockout_remaining_s: self.er_lockout_remaining_s,
                prev_zone_temp_c: self.prev_zone_temp_c,
                er_soft_lockout: self.er_soft_lockout,
                soft_lockout_elapsed_s: self.soft_lockout_elapsed_s,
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
                max_oat_supplemental_c: self.max_oat_supplemental_c,
                hp_available: self.hp_available,
                er_was_on: self.er_was_on,
                startup_c_d: self.hvac.runtime.startup.c_d,
                startup_time_since_start_min: self.hvac.runtime.startup.time_since_start_min,
                startup_was_on: self.hvac.runtime.startup.was_on,
                startup_reset_count: self.hvac.runtime.startup.reset_count,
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
            HEATER_CHECKPOINT_VERSION,
            "Heater",
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: HeaterState = load_versioned(
            state,
            HEATER_CHECKPOINT_VERSION,
            "Heater",
            self.descriptor.id,
        )?;
        let (duct, duct_modified) = match decoded.duct {
            Some(snapshot) => (self.hvac.validate_duct_snapshot(snapshot)?, true),
            None => (self.hvac.validate_initial_duct_snapshot()?, false),
        };
        if !decoded.plf_state.is_finite() || decoded.plf_state <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "Heater {:?} checkpoint has invalid plf_state {}; expected finite value > 0",
                self.descriptor.id, decoded.plf_state
            )));
        }
        let supports_remote_dr = self
            .descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE);
        decoded
            .controller
            .metadata()
            .validate_remote_dr_support(supports_remote_dr)?;
        crate::hvac::helpers::validate_checkpointed_dr_duration_s(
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
        // retaining a capacity request, load fraction, or parked error from
        // the replaced run's unfinished step.
        self.hvac.clear_control_preparation();
        self.hvac.clear_duct_step_context();
        self.ideal_capacity_w = 0.0;
        self.ideal_capacity_signal_arrived = false;
        self.ctrl_load_fraction = 1.0;
        // The electric-resistance strip's delivered power belongs to the
        // attempted step only: cleared before the work, set on commit.
        self.last_backup_er_w = None;
        // Crankcase draw and any companion interlock input are transient
        // and recomputed by the next step after a restore.
        self.crankcase_heater_w = 0.0;
        self.companion_compressor_rtf = 0.0;
        let _ = self.hvac.take_control_error();
        if duct_modified {
            self.hvac.commit_duct_snapshot(duct);
        } else {
            self.hvac.commit_initial_duct_snapshot(duct);
        }
        let needs_humidity = self.hvac.dynamic_ducts_active();
        self.hvac
            .rebuild_thermal_ports(&mut self.ports, needs_humidity);
        self.hvac.thermostat_fsm.mode = decoded.mode;
        self.hvac.runtime.duty_cycle = decoded.duty_cycle;
        self.hvac.thermostat_fsm.last_mode_switch_at = decoded.last_mode_switch_at;
        self.hvac.thermostat_fsm.mode_start_at = decoded.mode_start_at;
        self.hvac.thermostat_fsm.runtime_setpoints = decoded.runtime_setpoints;
        self.operating_mode = decoded.operating_mode;
        self.run_time_s = decoded.run_time_s;
        self.cycle_on_steps = decoded.cycle_on_steps;
        self.cycle_off_steps = decoded.cycle_off_steps;
        self.defrost_active = decoded.defrost_active;
        self.defrost_time_fraction = decoded.defrost_time_fraction;
        self.defrost_accumulator_s = decoded.defrost_accumulator_s;
        let tracker_state_code = decoded.defrost_cycle_tracker.state.code();
        let tracker_frost_s = decoded.defrost_cycle_tracker.accumulated_frost_s;
        let tracker_elapsed_s = decoded.defrost_cycle_tracker.defrost_elapsed_s;
        self.defrost_cycle_tracker = decoded.defrost_cycle_tracker;
        self.pan_heater_on = decoded.pan_heater_on;
        self.last_er_off_at = decoded.last_er_off_at;
        self.er_was_on = decoded.er_was_on;
        self.hvac.runtime.startup.c_d = decoded.startup_c_d;
        self.hvac.runtime.startup.time_since_start_min = decoded.startup_time_since_start_min;
        self.hvac.runtime.startup.was_on = decoded.startup_was_on;
        self.hvac.runtime.startup.reset_count = decoded.startup_reset_count;
        self.hvac.runtime.plf_state = decoded.plf_state;
        self.hvac.runtime.last_speed_index = decoded.last_speed_index;
        self.hvac.runtime.last_speed_frac = decoded.last_speed_frac;
        // The moment's assembled base restores with the draw it un-scales;
        // a non-finite or non-positive report is no base.
        self.last_nominal_draw_w = decoded
            .last_nominal_draw_w
            .filter(|nominal_w| nominal_w.is_finite() && *nominal_w > 0.0);
        self.ctrl_duty_cycle = decoded.ctrl_duty_cycle;
        self.ctrl_power_limit_w = decoded.ctrl_power_limit_w.unwrap_or(f64::INFINITY);
        self.ctrl_mode_override = decoded.ctrl_mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_setpoint_offset_c = decoded.dr_setpoint_offset_c;
        self.dr_load_fraction = decoded.dr_load_fraction;
        self.dr_duty_cycle = decoded.dr_duty_cycle;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        self.hp_available = decoded.hp_available;
        self.max_oat_supplemental_c = decoded.max_oat_supplemental_c;
        self.hvac.controller = decoded.controller.metadata();
        self.hvac.runtime.time_at_current_speed_s = decoded.time_at_current_speed_s;
        self.hvac.thermostat_fsm.min_on_time_s = decoded.min_on_time_s;
        self.hvac.thermostat_fsm.min_off_time_s = decoded.min_off_time_s;

        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry
            .insert(tk::THERMAL_OUTPUT_W, decoded.thermal_output_w);
        self.telemetry.insert(tk::SPEED_INDEX, decoded.speed_index);
        self.telemetry
            .insert(tk::SPEED_FRAC, decoded.last_speed_frac);
        self.telemetry
            .insert(tk::OPERATING_MODE, decoded.operating_mode.as_code());
        // PLF restores directly from the persisted `plf_state`, matching the
        // committed step across both ideal full-on discrete brackets and
        // standalone or forced full-duty runs. Runtime stays zero at the
        // restore instant because compressor draw is not checkpointed; the
        // next step recomputes both from actual operation.
        self.telemetry
            .insert(tk::PART_LOAD_FACTOR, decoded.plf_state);
        self.telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
        self.telemetry.insert(tk::CRANKCASE_KW, 0.0);
        self.telemetry.insert(tk::DUCT_INFILTRATION_W, 0.0);
        self.telemetry.insert(
            tk::DEFROST_ACTIVE,
            if decoded.defrost_active { 1.0 } else { 0.0 },
        );
        self.telemetry
            .insert(tk::DEFROST_CYCLE_STATE, tracker_state_code);
        self.telemetry
            .insert(tk::DEFROST_ACCUMULATED_FROST_S, tracker_frost_s);
        self.telemetry
            .insert(tk::DEFROST_ELAPSED_S, tracker_elapsed_s);
        self.prev_base_setpoint = decoded.prev_base_setpoint;
        self.er_lockout_remaining_s = decoded.er_lockout_remaining_s;
        self.prev_zone_temp_c = decoded.prev_zone_temp_c;
        self.er_soft_lockout = decoded.er_soft_lockout;
        self.soft_lockout_elapsed_s = decoded.soft_lockout_elapsed_s;
        // The step-local lockout eligibility is not checkpointed: the restored
        // unit re-resolves it from the current step's prepared or committed
        // decision before any delivery read.
        self.step_er_allowed_by_lockout = false;
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal where the checkpoint
        // carries the face: electric from `electric_w`, thermal from
        // `thermal_output_w`, mode from the checkpointed `operating_mode`
        // (the pair the step published was guard-valid), speed from the
        // restored `last_speed_index`, setpoint from the restored
        // thermostat state (mode-keyed with the restored DR offset, as
        // the step keys it). COP and main power are not checkpointed: both
        // stay None at the restore instant and are recomputed on the next step,
        // rather than inventing a zero COP from the operating-mode label alone.
        // `CoreOutput::default()` (all fields `None`) violates the
        // presence rules for every
        // declared capability
        // (ELECTRIC/HAS_MODE/THERMAL/HAS_SPEED/HAS_SETPOINT/HAS_COP/
        // REACTIVE) — the restore contract is that a checkpoint restores
        // a state `validate_core_contract` accepts.
        let sp = self.hvac.effective_setpoints();
        let active_setpoint_c = match decoded.operating_mode {
            OperatingMode::Cooling => sp.cooling_c,
            _ => sp.heating_c + self.dr_setpoint_offset_c,
        };
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(decoded.electric_w.max(0.0))),
                reactive_power_var: Some(0.0),
                // A declared FUEL capability (combustion backup) must be
                // satisfied on the restored output too; the burner state is
                // not checkpointed, so the restored instant carries the
                // zero-burn flow and the next step recomputes it.
                fuel_w: self.backup_fuel_type.map(|fuel_type| FuelPower {
                    fuel_type,
                    consumption_w: 0.0,
                }),
                thermal_output_w: Some(decoded.thermal_output_w),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(decoded.operating_mode),
                soc: None,
                speed_index: Some(self.hvac.runtime.last_speed_index as u8),
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance {
                cop: None,
                main_power_w: None,
            },
        };

        Ok(())
    }

    /// The heater's control arm (reached via the `Equipment` trait's
    /// `apply_signal` forwarder above).
    fn apply_control_unchecked(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        signal.validate_numeric_bounds()?;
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
                self.ideal_capacity_w = *capacity_w;
                self.ideal_capacity_signal_arrived = true;
            }
            ControlSignal::MaxCapacityFraction { fraction } => {
                self.hvac.control.max_capacity_fraction = *fraction;
            }
            _ => {
                self.hvac.apply_control_signal(signal)?;
            }
        }
        Ok(())
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        if !self.use_ideal {
            return None;
        }
        let setpoint = self.hvac.effective_setpoints().heating_c + self.dr_setpoint_offset_c;
        self.hvac.config.zone_id.map(|zone| (zone, setpoint))
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        let bus_id = self.electrical_bus_id();
        if self.hvac.has_control_error()
            || !env.grid.bus_energized(bus_id)
            || env.unavailable_periods.zeroes_space_heating()
            || matches!(self.ctrl_mode_override, Some(OperatingMode::Off))
            || self.dr_load_fraction <= 0.0
            || self.hvac.config.space_fraction <= 0.0
            || !self.hvac.has_served_zone_delivery()
        {
            return false;
        }
        if self.ideal_request_holds_off() {
            return false;
        }
        // A forced mode bypasses the compressor lockout and the ER eligibility
        // gates in the committing pass, so its delivery follows the forced
        // control plus the load and power-limit multipliers alone.
        if let Some(mode) = self.ctrl_mode_override {
            return self.forced_mode_delivers(env, mode, self.ideal_capacity_w);
        }
        let Ok(zone_id) = self.hvac.config.served_zone() else {
            return false;
        };
        let Ok(zone) = lookup_zone(env, zone_id) else {
            return false;
        };
        let thermostat_heating_call = self
            .hvac
            .thermostat_fsm
            .preview_mode_at_prepared(env, zone.temperature_c)
            == ThermostatMode::Heating;
        // Mirror `resolve_control`: a positive ideal request engages heating
        // from the deadband instead of waiting for the thermostat latch.
        let ideal_heating_call = self.use_ideal && self.ideal_capacity_w > f64::EPSILON;
        if !thermostat_heating_call && !ideal_heating_call {
            return false;
        }
        let base_setpoint = self.hvac.effective_setpoints().heating_c;
        let setpoint = base_setpoint + self.dr_setpoint_offset_c;
        self.heating_delivers(env, zone.temperature_c, setpoint, self.ideal_capacity_w)
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        _target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        if !self.use_ideal
            || self.hvac.has_control_error()
            || self.hvac.config.space_fraction <= 0.0
            || !self.hvac.has_served_zone_delivery()
            || self.hvac.control_forced_off
        {
            return false;
        }
        if let Some(mode) = self.ctrl_mode_override {
            // A positive request whose DSE inversion routes nothing to the
            // served zone stays fail-closed, matching `ideal_request_holds_off`.
            if solved_capacity_w > f64::EPSILON
                && self.hvac.pre_dse_capacity_w(solved_capacity_w) <= f64::EPSILON
            {
                return false;
            }
            return self.forced_mode_delivers(env, mode, solved_capacity_w);
        }
        if solved_capacity_w <= 1.0 {
            return false;
        }
        let Ok(zone_id) = self.hvac.config.served_zone() else {
            return false;
        };
        let Ok(zone) = lookup_zone(env, zone_id) else {
            return false;
        };
        let base_setpoint = self.hvac.effective_setpoints().heating_c;
        let setpoint = base_setpoint + self.dr_setpoint_offset_c;
        self.heating_delivers(env, zone.temperature_c, setpoint, solved_capacity_w)
    }

    /// Whether an active mode override forces a heating call that bypasses
    /// thermostat, lockout, and ER eligibility gates.
    fn forced_heating_call_active(&self) -> bool {
        self.ctrl_mode_override
            .is_some_and(|mode| self.forced_mode_has_call(mode))
    }

    /// Whether an arrived ideal-capacity request is authoritative this step.
    /// Non-forced operation honors any arrived request; an active forced
    /// heating call treats only a strictly positive request as authoritative
    /// and falls back to full-duty forced delivery for zero/wrong-sign ones.
    fn has_authoritative_ideal_request(&self) -> bool {
        self.use_ideal
            && self.ideal_capacity_signal_arrived
            && (!self.forced_heating_call_active() || self.ideal_capacity_w > f64::EPSILON)
    }

    /// Whether the current solver request authoritatively suppresses all
    /// heating work: an arrived zero/wrong-sign request outside a forced
    /// heating call, or a positive request whose DSE inversion fails closed
    /// to zero.
    fn ideal_request_holds_off(&self) -> bool {
        // A forced heating mode owns the delivery decision: a zero request
        // means no solved request arrived, so the full-duty forced fallback
        // still runs. A non-heating override holds off like any other step.
        if self
            .ctrl_mode_override
            .is_some_and(|mode| self.forced_mode_has_call(mode))
        {
            return false;
        }
        self.use_ideal
            && ((self.has_authoritative_ideal_request() && self.ideal_capacity_w <= f64::EPSILON)
                || (self.ideal_capacity_w > f64::EPSILON
                    && self.hvac.pre_dse_capacity_w(self.ideal_capacity_w) <= f64::EPSILON))
    }

    fn refresh_ideal_capacity_staging(&mut self, env: &EnvironmentState) {
        // A unit declared to serve none of its axis load stays in `Standby`:
        // the sequential leg's request (zero or non-zero) must never re-arm
        // it. `update_control` already committed `Standby`; preserve it.
        if self.hvac.config.space_fraction <= 0.0 {
            self.hvac.control_forced_off = true;
            self.reset_staging();
            if self.operating_mode != OperatingMode::Off {
                self.operating_mode = OperatingMode::Standby;
            }
            return;
        }
        if matches!(self.ctrl_mode_override, Some(OperatingMode::Off))
            || self.dr_load_fraction <= 0.0
        {
            self.hvac.control_forced_off = true;
            self.reset_staging();
            self.operating_mode = OperatingMode::Off;
            return;
        }
        if self.hvac.control_forced_off || self.ctrl_mode_override.is_some() {
            return;
        }
        if !self.use_ideal {
            return;
        }
        // An arrived ideal request is authoritative: a zero or wrong-sign
        // request holds the unit off rather than falling through to the
        // thermostat mode and `resolve_heating_staging`'s no-request
        // placeholder, which selects the top stage. A positive request whose
        // duct DSE routes nothing to the served zone holds off the same way.
        if self.ideal_request_holds_off() {
            self.reset_staging();
            self.operating_mode = OperatingMode::Off;
            return;
        }
        // Mirror `resolve_control`'s heating-call gate: a thermostat call or a
        // positive ideal request. A revised request that dropped to zero while
        // the thermostat is not calling releases the ideal-only call rather
        // than leaving the previous bracket, duty, and operating mode to
        // deliver heat the current solve did not request.
        let heating_call = self.hvac.thermostat_fsm.mode == ThermostatMode::Heating
            || self.ideal_capacity_w > f64::EPSILON;
        if !heating_call {
            self.reset_staging();
            self.operating_mode = OperatingMode::Off;
            return;
        }
        let Ok(zone_id) = self.hvac.config.served_zone() else {
            return;
        };
        let Ok(zone) = lookup_zone(env, zone_id) else {
            return;
        };
        let base_setpoint = self.hvac.effective_setpoints().heating_c;
        let setpoint = base_setpoint + self.dr_setpoint_offset_c;
        // Reuse the committing pass's resolved lockout eligibility rather than
        // re-reading the post-commit clocks, which the commit has already
        // advanced past the decision it applied. The ideal request can arrive
        // after `update_control` returned on its no-call path, so advance the
        // compressor availability hysteresis the committing pass would have.
        let hp_available = self.update_hp_availability(env.weather.outdoor_temp_c);
        let control = self.resolve_heating_staging(
            env,
            zone.temperature_c,
            setpoint,
            self.step_er_allowed_by_lockout,
            hp_available,
        );
        self.hvac.commit_speed_selection(SpeedSelection {
            speed_index: control.speed_index,
            speed_frac: control.speed_frac,
            part_load_ratio: control.duty_cycle,
        });
        self.hvac.runtime.duty_cycle = control.duty_cycle;
        self.operating_mode = match (control.hp_on, control.er_on) {
            (true, true) => OperatingMode::HeatingHPAndER,
            (true, false) => OperatingMode::HeatingHP,
            (false, true) => OperatingMode::HeatingER,
            (false, false) => OperatingMode::Off,
        };
        self.er_was_on = control.er_on;
    }

    /// Hold the unit off at the current step's staging: zero the selected
    /// speed and duty, and release the ER latch. The caller sets the mode.
    fn reset_staging(&mut self) {
        self.hvac.runtime.last_speed_index = 0;
        self.hvac.runtime.last_speed_frac = 0.0;
        self.hvac.runtime.duty_cycle = 0.0;
        self.er_was_on = false;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, ControlSignal, DRLevel, EnvironmentState, FuelType, GridState, HaresError,
        HvacControllerMetadata, HvacControllerSnapshot, HvacControllerUpdate, OperatingMode,
        PortSlots, ScheduleSource, ScheduleSourceConfig, ThermalAccumulator, WeatherState, ZoneId,
        ZoneState, telemetry_keys as tk,
    };

    use super::super::constants::{DEFROST_CAPACITY_MULTIPLIER_BASE, MSHP_DEFAULT_STAGE_RATIOS};
    use super::super::defrost::{DefrostInputs, DefrostResult, DefrostStrategy, evaluate_defrost};
    use super::{
        ASHPHeater, GshpHeater, HEATER_CHECKPOINT_VERSION, HeaterState, MinisplitHeater,
        SpeedControlMode, WshpHeater,
    };
    use crate::hvac::RuntimeSetpointOverride;
    use crate::hvac::ThermostatMode;
    use crate::hvac::heating_config::HvacSetpointConfig;
    use crate::{
        DefrostConfig, DefrostControl, Equipment, EquipmentConfig, HeatPumpCommonConfig,
        HeatPumpHeaterConfig,
    };
    use crate::{load_versioned, try_save_versioned};
    use hares_physics::constants::KW_TO_W;

    fn env(zone_temp_c: f64, outdoor_c: f64, outdoor_w: f64) -> EnvironmentState {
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
                outdoor_humidity_ratio: outdoor_w,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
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

    fn heater_typed_config() -> HeatPumpHeaterConfig {
        HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(0.33),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(4_000.0),
                backup_eir: None,
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 1,
                is_mini_split: false,
                shr: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: Default::default(),
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                min_compressor_fraction: None,
                eir_part_load_benefit: None,
                er_stages: 1,
                charge_defect_ratio: None,
                ..Default::default()
            },
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            heating_capacity_retention_fraction: None,
            heating_capacity_retention_temp_c: None,
            defrost: DefrostConfig::default(),
            crankcase_capacity_curve_coeffs: None,
            crankcase_heater_threshold_c: None,
            crankcase_heater_w: Some(0.0),
        }
    }

    // -----------------------------------------------------------------------
    // MSHP minimum compressor speed — hardcoded stage regression tests
    //
    // These tests have direct struct access so they can verify stage values.
    // -----------------------------------------------------------------------

    fn mshp_typed_config(rated_w: f64) -> HeatPumpHeaterConfig {
        HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(rated_w),
                heating_eir: Some(0.25),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: None,
                backup_eir: None,
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 1,
                is_mini_split: true,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: Default::default(),
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                min_compressor_fraction: None,
                eir_part_load_benefit: None,
                er_stages: 1,
                charge_defect_ratio: None,
                ..Default::default()
            },
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            heating_capacity_retention_fraction: None,
            heating_capacity_retention_temp_c: None,
            defrost: DefrostConfig::default(),
            crankcase_capacity_curve_coeffs: None,
            crankcase_heater_threshold_c: None,
            crankcase_heater_w: None,
        }
    }

    #[test]
    fn mshp_default_stages_follow_ochre_stage_table() {
        // With no stage list and no declared minimum, the MSHP's default stage
        // table is OCHRE's "HVAC Multispeed Parameters.csv" `MSHP Heater` row:
        // capacity ratios 0.40/0.60/0.80/1.20 of rated, the top stage exceeding
        // rated (HVAC.py:774-786 applies the row to every mini-split; a missing
        // row raises). The per-stage COP columns are adopted at the resolve
        // layer; this fallback layer has no CSV access and keeps the flat EIR.
        const RATED_W: f64 = 10_000.0;

        let typed = mshp_typed_config(RATED_W);
        let cfg = EquipmentConfig::from_typed(
            "mshp_stages".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &e).unwrap();

        let stages = &eq.core.hvac.config.heating_capacities_w;
        assert_eq!(stages.len(), 4, "MSHP must generate exactly 4 speed stages");

        let expected: Vec<f64> = MSHP_DEFAULT_STAGE_RATIOS
            .iter()
            .map(|r| RATED_W * r)
            .collect();
        for (i, (&actual, &exp)) in stages.iter().zip(expected.iter()).enumerate() {
            assert!(
                (actual - exp).abs() < 1.0,
                "stage {} capacity = {:.1} W, expected {:.1} W \
                 (OCHRE MSHP Heater Capacity Ratio {} = {:.2} of rated)",
                i + 1,
                actual,
                exp,
                i + 1,
                MSHP_DEFAULT_STAGE_RATIOS[i],
            );
        }
    }

    /// A custom mini-split stage table, rather than the generated four-stage
    /// table, is the stage count flow-fraction validation must use.
    #[test]
    fn mshp_accepts_flow_fraction_curves_matching_custom_stage_table() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
        // The sibling cooling table is not the heater's curve-count contract.
        typed.common.stage_cooling_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.capacity_biquadratic_coeffs = Some("[[2.0,0,0,0,0,0]]".to_string());
        typed.common.eir_biquadratic_coeffs = Some("[[0.5,0,0,0,0,0]]".to_string());
        typed.common.cap_ff_coeffs = Some("[[0.5,0.5,0.0],[0.8,0.4,0.0]]".to_string());
        typed.common.eir_ff_coeffs = Some("[[1.0,0.0,0.0],[0.6,0.2,0.0]]".to_string());
        let cfg = EquipmentConfig::from_typed(
            "mshp_custom_stages".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let environment = env(18.0, 5.0, 0.004);
        let mut eq = MinisplitHeater::new(cfg.clone());
        eq.init(&cfg, &environment)
            .expect("two flow-fraction curves match the two custom stages");

        // The ASHP wrapper honors the same typed is_mini_split contract.
        let mut ashp = ASHPHeater::new(cfg.clone());
        ashp.init(&cfg, &environment)
            .expect("the ASHP wrapper accepts the same custom mini-split ladder");
        assert_eq!(ashp.core.hvac.config.heating_capacities_w.len(), 2);

        for (curve_index, expected) in [(0, 2.0), (2, 2.4), (1, 0.5), (3, 0.4)] {
            let (_, actual) =
                eq.core
                    .hvac
                    .evaluate_biquadratic_with_flow(curve_index, 20.0, 5.0, 1.0);
            assert!(
                (actual - expected).abs() < 1e-12,
                "curve {curve_index} must use its own stage's flow curve: expected {expected}, got {actual}"
            );
        }
    }

    #[test]
    fn mshp_rejects_flow_fraction_curves_beyond_custom_stage_table() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
        typed.common.capacity_biquadratic_coeffs = Some("[[2.0,0,0,0,0,0]]".to_string());
        typed.common.eir_biquadratic_coeffs = Some("[[0.5,0,0,0,0,0]]".to_string());
        typed.common.cap_ff_coeffs =
            Some("[[0.5,0.5,0.0],[0.6,0.4,0.0],[0.7,0.3,0.0],[0.8,0.2,0.0]]".to_string());
        let cfg = EquipmentConfig::from_typed(
            "mshp_custom_stages".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0, 5.0, 0.004))
            .expect_err("four flow-fraction curves on two custom stages must fail");
        assert!(
            err.to_string().contains("equipment has 2 speed stage(s)"),
            "the error must name the initialized stage count, got: {err}"
        );
    }

    /// A custom multi-stage mini-split heater without explicit biquadratic
    /// curves must receive the matching default curve pair count and both
    /// initialize and step cleanly.
    #[test]
    fn mshp_custom_stage_table_without_explicit_biquadratic_curves_initializes_and_steps() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.heating_capacity_w = None;
        typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
        typed.common.backup_capacity_w = Some(0.0);
        let cfg = EquipmentConfig::from_typed(
            "mshp_custom_default_curves".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let environment = env(18.0, 5.0, 0.004);
        let mut eq = MinisplitHeater::new(cfg.clone());
        eq.init(&cfg, &environment)
            .expect("2-stage mini-split without explicit biquadratic curves must initialize");
        assert_eq!(eq.core.hvac.config.heating_capacities_w.len(), 2);
        assert_eq!(eq.core.hvac.config.biquadratic_coeffs.len(), 4);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .expect("2-stage mini-split must step cleanly");
        assert!(
            eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0) > 0.0,
            "heating step must deliver positive HP capacity"
        );

        let mut ashp = ASHPHeater::new(cfg.clone());
        ashp.init(&cfg, &environment)
            .expect("ASHP wrapper with is_mini_split and 2 custom stages must initialize");
        assert_eq!(ashp.core.hvac.config.heating_capacities_w.len(), 2);
        assert_eq!(ashp.core.hvac.config.biquadratic_coeffs.len(), 4);
    }

    /// An ASHP wrapper marked `is_mini_split: true` with no explicit stage
    /// table expands to 4 stages, so 4-stage flow curves must initialize cleanly.
    #[test]
    fn ashp_wrapper_mini_split_without_stage_table_accepts_four_stage_flow_curves() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.stage_heating_capacities_w = None;
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.cap_ff_coeffs =
            Some("[[0.9,0.1,0.0],[0.95,0.05,0.0],[1.0,0.0,0.0],[1.05,-0.05,0.0]]".to_string());
        typed.common.eir_ff_coeffs =
            Some("[[1.0,0.0,0.0],[0.95,0.05,0.0],[0.9,0.1,0.0],[0.85,0.15,0.0]]".to_string());
        let cfg = EquipmentConfig::from_typed(
            "ashp_ms_default_four".to_string(),
            "ASHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env(18.0, 5.0, 0.004))
            .expect("ASHP wrapper with is_mini_split and 4-stage flow curves must initialize");
        assert_eq!(eq.core.hvac.config.heating_capacities_w.len(), 4);
        assert_eq!(eq.core.hvac.config.cap_ff_coeffs.len(), 4);
        assert_eq!(eq.core.hvac.config.eir_ff_coeffs.len(), 4);
    }

    /// A 1-stage `stage_heating_capacities_w` on a mini-split expands to 4
    /// stages in `HeatPumpHeaterCore::init`, so 4-stage flow curves must pass.
    #[test]
    fn mshp_single_entry_stage_table_accepts_four_stage_flow_curves() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.stage_heating_capacities_w = Some(vec![10_000.0]);
        typed.common.cap_ff_coeffs =
            Some("[[0.9,0.1,0.0],[0.95,0.05,0.0],[1.0,0.0,0.0],[1.05,-0.05,0.0]]".to_string());
        typed.common.eir_ff_coeffs =
            Some("[[1.0,0.0,0.0],[0.95,0.05,0.0],[0.9,0.1,0.0],[0.85,0.15,0.0]]".to_string());
        let cfg = EquipmentConfig::from_typed(
            "mshp_single_stage_expand".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        eq.init(&cfg, &env(18.0, 5.0, 0.004)).expect(
            "1-entry mini-split table expands to 4 stages and must accept 4-stage flow curves",
        );
        assert_eq!(eq.core.hvac.config.heating_capacities_w.len(), 4);
    }

    /// A two-stage mini-split heater runs its declared two-stage ladder with
    /// time-based two-speed control, keeping the ductless `duct_dse = 1.0` and
    /// the pan heater intact.
    #[test]
    fn mshp_two_stage_typed_config_runs_two_speed_time() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.number_of_speeds = 2;
        typed.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedTime);
        typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 10_000.0]);
        typed.common.stage_heating_eirs = Some(vec![0.30, 0.28]);
        let cfg = EquipmentConfig::from_typed(
            "mshp_two_stage".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(15.0, -5.0, 0.004);
        eq.init(&cfg, &e)
            .expect("a two-stage mini-split initializes");
        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedTime
        );
        assert_eq!(
            eq.core.hvac.config.heating_capacities_w,
            vec![4_000.0, 10_000.0]
        );
        assert_eq!(eq.core.hvac.config.duct_dse, 1.0);
        assert_eq!(
            eq.core.pan_heater_w,
            super::super::constants::MSHP_PAN_HEATER_DEFAULT_KW * KW_TO_W
        );
        eq.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("the two-stage heater steps");
        assert!(
            ports.thermal[0].sensible_gain_w > 0.0,
            "two-speed heating must add heat, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// A two-stage mini-split heater declared with only a rated capacity (no
    /// resolved stage table, as a degraded multi-speed resolution leaves it)
    /// still builds a two-stage ladder, so the built ladder matches the
    /// declared stage count instead of failing the curve-count contract with a
    /// single stage.
    #[test]
    fn mshp_two_stage_without_stage_table_expands_to_two_stage_fallback() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.number_of_speeds = 2;
        typed.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedTime);
        typed.common.stage_heating_capacities_w = None;
        let cfg = EquipmentConfig::from_typed(
            "mshp_two_stage_fallback".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(15.0, -5.0, 0.004);
        eq.init(&cfg, &e)
            .expect("a two-stage mini-split without a stage table initializes");
        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedTime
        );
        assert_eq!(
            eq.core.hvac.config.heating_capacities_w,
            vec![4_000.0, 12_000.0],
            "the declared two-stage fallback keeps the 0.4/1.2 endpoints"
        );
        assert_eq!(eq.core.hvac.config.duct_dse, 1.0);
        assert_eq!(
            eq.core.hvac.runtime.plf_cooling_degradation_coeff, 0.11,
            "two-speed control uses its own cycling degradation coefficient"
        );
        eq.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("the two-stage fallback heater steps");
        assert!(
            ports.thermal[0].sensible_gain_w > 0.0,
            "two-speed heating must add heat, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// A single-stage mini-split heater runs its single declared stage without
    /// expanding to the four-stage default ladder.
    #[test]
    fn mshp_single_stage_typed_config_does_not_expand() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.number_of_speeds = 1;
        typed.common.speed_control_mode = Some(SpeedControlMode::SingleSpeed);
        let cfg = EquipmentConfig::from_typed(
            "mshp_single_stage".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(15.0, -5.0, 0.004);
        eq.init(&cfg, &e)
            .expect("a single-stage mini-split initializes");
        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            SpeedControlMode::SingleSpeed
        );
        assert_eq!(eq.core.hvac.config.heating_capacities_w, vec![10_000.0]);
        assert_eq!(eq.core.hvac.config.duct_dse, 1.0);
        assert_eq!(
            eq.core.pan_heater_w,
            super::super::constants::MSHP_PAN_HEATER_DEFAULT_KW * KW_TO_W
        );
        eq.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(60), &mut ports)
            .expect("the single-stage heater steps");
        assert!(
            ports.thermal[0].sensible_gain_w > 0.0,
            "single-speed heating must add heat, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// An empty `stage_heating_capacities_w` must fall through to the heater's
    /// empty-table diagnostic rather than failing early in flow-curve validation
    /// with "equipment has 0 speed stage(s)".
    #[test]
    fn mshp_empty_stage_table_reports_empty_stage_table_error() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.stage_heating_capacities_w = Some(vec![]);
        typed.common.cap_ff_coeffs =
            Some("[[0.9,0.1,0.0],[0.95,0.05,0.0],[1.0,0.0,0.0],[1.05,-0.05,0.0]]".to_string());
        let cfg = EquipmentConfig::from_typed(
            "mshp_empty_stage_table".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0, 5.0, 0.004))
            .expect_err("empty stage table must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("stage_heating_capacities_w is empty"),
            "must report empty stage table error; got: {msg}"
        );
        assert!(
            !msg.contains("equipment has 0 speed stage(s)"),
            "must not fail early with 0 speed stages; got: {msg}"
        );
    }

    /// `eir_plr_coefficients` must match the initialized stage count unless a
    /// single broadcast curve is provided.
    #[test]
    fn heater_init_validates_eir_plr_curve_count() {
        let build_cfg = |eir_plr: &str| {
            let mut typed = mshp_typed_config(10_000.0);
            typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.common.eir_plr_coefficients = Some(eir_plr.to_string());
            EquipmentConfig::from_typed(
                "mshp_plr_count".to_string(),
                "MSHP Heater".to_string(),
                typed,
            )
            .unwrap()
        };

        // 3 curves on a 2-stage unit must fail closed.
        let bad_cfg = build_cfg("[[0.7,0.3,0.0],[0.8,0.2,0.0],[1.0,0.0,0.0]]");
        let mut eq = MinisplitHeater::new(bad_cfg.clone());
        let err = eq
            .init(&bad_cfg, &env(18.0, 5.0, 0.004))
            .expect_err("3 eir_plr curves on a 2-stage unit must fail");
        assert!(
            err.to_string().contains("eir_plr_coefficients"),
            "error must name eir_plr_coefficients; got: {err}"
        );

        // 1-triple broadcast succeeds.
        let broadcast_cfg = build_cfg("[[0.75,0.25,0.0]]");
        let mut eq_b = MinisplitHeater::new(broadcast_cfg.clone());
        eq_b.init(&broadcast_cfg, &env(18.0, 5.0, 0.004))
            .expect("1-triple eir_plr_coefficients broadcasts across 2 stages");

        // Exact 2-triple match succeeds.
        let exact_cfg = build_cfg("[[0.75,0.25,0.0],[1.0,0.0,0.0]]");
        let mut eq_e = MinisplitHeater::new(exact_cfg.clone());
        eq_e.init(&exact_cfg, &env(18.0, 5.0, 0.004))
            .expect("2-triple eir_plr_coefficients matches 2 stages");
    }

    #[test]
    fn mshp_eir_identical_across_all_stages() {
        // The fallback layer's default EIRs are flat (no part-load benefit);
        // the OCHRE CSV's per-stage COP columns are adopted at the resolve
        // layer, which owns the CSV lookup for HPXML inputs.
        const RATED_W: f64 = 10_000.0;
        const BASE_EIR: f64 = 0.25;

        let typed = mshp_typed_config(RATED_W);
        let cfg =
            EquipmentConfig::from_typed("mshp_eir".to_string(), "MSHP Heater".to_string(), typed)
                .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &e).unwrap();

        let eirs = &eq.core.hvac.config.eir_by_stage;
        assert_eq!(eirs.len(), 4, "MSHP must generate 4 EIR values");

        for (i, &eir) in eirs.iter().enumerate() {
            assert!(
                (eir - BASE_EIR).abs() < 1e-9,
                "stage {} EIR = {:.6}, expected base EIR {:.4} (flat — no part-load benefit). \
                 OCHRE uses per-stage COP values.",
                i + 1,
                eir,
                BASE_EIR,
            );
        }
    }

    #[test]
    fn mshp_min_compressor_fraction_30_produces_correct_stages() {
        // A declared min_compressor_fraction (HPXML MinimumCapacity) keeps the
        // even family from that fraction as the explicit override: 0.30 with 4
        // stages produces [0.30, 0.5333, 0.7667, 1.00] of rated capacity.
        // stage[i] = rated * (min_frac + (1 - min_frac) * i / (n - 1))
        const RATED_W: f64 = 10_000.0;

        let mut typed = mshp_typed_config(RATED_W);
        typed.common.min_compressor_fraction = Some(0.30);
        let cfg =
            EquipmentConfig::from_typed("mshp_min30".to_string(), "MSHP Heater".to_string(), typed)
                .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &e).unwrap();

        let stages = &eq.core.hvac.config.heating_capacities_w;
        assert_eq!(stages.len(), 4);

        let min_frac = 0.30_f64;
        let expected: Vec<f64> = (0..4)
            .map(|i| RATED_W * (min_frac + (1.0 - min_frac) * i as f64 / 3.0))
            .collect();

        for (i, (&actual, &exp)) in stages.iter().zip(expected.iter()).enumerate() {
            assert!(
                (actual - exp).abs() < 0.5,
                "stage {} capacity = {:.2} W, expected {:.2} W",
                i + 1,
                actual,
                exp,
            );
        }
        assert!(
            (stages[0] - RATED_W * 0.30).abs() < 0.5,
            "stage 1 must be 30% of rated; got {:.2} W",
            stages[0],
        );
        assert!(
            (stages[3] - RATED_W).abs() < 0.5,
            "stage 4 must be 100% of rated; got {:.2} W",
            stages[3],
        );
    }

    #[test]
    fn mshp_declared_min_compressor_fraction_25_keeps_even_family() {
        // A declared min_compressor_fraction of exactly 0.25 is declared, not
        // undeclared: it must keep the even stage family [0.25, 0.50, 0.75,
        // 1.00] of rated, not collapse into the undeclared default's OCHRE
        // table (D-020). The previous sentinel compare (== 0.25) silently
        // discarded the declaration.
        const RATED_W: f64 = 10_000.0;

        let mut typed = mshp_typed_config(RATED_W);
        typed.common.min_compressor_fraction = Some(0.25);
        let cfg =
            EquipmentConfig::from_typed("mshp_min25".to_string(), "MSHP Heater".to_string(), typed)
                .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &e).unwrap();

        let stages = &eq.core.hvac.config.heating_capacities_w;
        let expected: Vec<f64> = (0..4)
            .map(|i| RATED_W * (0.25 + 0.75 * i as f64 / 3.0))
            .collect();
        for (i, (&actual, &exp)) in stages.iter().zip(expected.iter()).enumerate() {
            assert!(
                (actual - exp).abs() < 0.5,
                "stage {} capacity = {:.2} W, expected the even family's {:.2} W",
                i + 1,
                actual,
                exp,
            );
        }
    }

    #[test]
    fn mshp_fan_power_normalizes_to_the_top_stage() {
        // The declared fan power is the TOP stage's fan power, matching
        // OCHRE's normalization: fan power per unit flow divides by the max
        // flow rate, and the per-stage flows derive from the per-stage
        // capacities (HVAC.py:126-150). With the OCHRE default table the top
        // stage is 1.2 x rated, so sizing the fan before the stage expansion
        // would overdraw it by 20%.
        const RATED_W: f64 = 10_000.0;
        const FAN_POWER_W: f64 = 300.0;
        const AIRFLOW_M3_S_PER_W: f64 = 4.0e-5;

        let mut typed = mshp_typed_config(RATED_W);
        typed.common.fan_power_w = Some(FAN_POWER_W);
        typed.common.airflow_m3_s_per_w = Some(AIRFLOW_M3_S_PER_W);
        let cfg = EquipmentConfig::from_typed(
            "mshp_fan_norm".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &e).unwrap();

        let top_cap_w = eq
            .core
            .hvac
            .config
            .heating_capacities_w
            .last()
            .copied()
            .unwrap();
        let fan_power_per_m3_s = eq.core.hvac.config.fan_power_w_per_m3_s;
        let top_stage_fan_w = fan_power_per_m3_s * AIRFLOW_M3_S_PER_W * top_cap_w;
        assert!(
            (top_stage_fan_w - FAN_POWER_W).abs() < 1e-6,
            "top-stage fan power = {top_stage_fan_w} W, expected the declared {FAN_POWER_W} W"
        );
    }

    #[test]
    fn mshp_eir_part_load_benefit_reduces_low_speed_eir() {
        // eir_part_load_benefit = 0.15: eir[i] = rated_eir * (1 - 0.15 * (1 - frac[i])),
        // with frac[i] the stage's fraction of the top stage. With the OCHRE
        // default stage table the first stage sits at 0.40/1.20 of the top:
        //   eir[0] = 0.25 * (1 - 0.15 * (1 - 0.4/1.2)) = 0.25 * 0.9 = 0.225
        // At the top stage (frac = 1.0): eir[3] = 0.25 (unchanged).
        const RATED_W: f64 = 10_000.0;
        const BASE_EIR: f64 = 0.25;
        const BENEFIT: f64 = 0.15;

        let mut typed = mshp_typed_config(RATED_W);
        typed.common.eir_part_load_benefit = Some(BENEFIT);
        let cfg = EquipmentConfig::from_typed(
            "mshp_eir_benefit".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &e).unwrap();

        let eirs = &eq.core.hvac.config.eir_by_stage;
        assert_eq!(eirs.len(), 4);

        // First stage EIR must be lower than rated EIR.
        assert!(
            eirs[0] < BASE_EIR,
            "stage 1 EIR = {:.6} must be < rated EIR {:.4} with benefit={}",
            eirs[0],
            BASE_EIR,
            BENEFIT,
        );
        // Last stage EIR must equal rated EIR.
        assert!(
            (eirs[3] - BASE_EIR).abs() < 1e-9,
            "stage 4 EIR = {:.6} must equal rated EIR {:.4}",
            eirs[3],
            BASE_EIR,
        );
        // Verify the formula explicitly at stage 1 (frac = 0.4/1.2):
        let frac_0 = MSHP_DEFAULT_STAGE_RATIOS[0] / MSHP_DEFAULT_STAGE_RATIOS[3];
        let expected_eir_0 = BASE_EIR * (1.0 - BENEFIT * (1.0 - frac_0));
        assert!(
            (eirs[0] - expected_eir_0).abs() < 1e-9,
            "stage 1 EIR = {:.6}, expected {:.6}",
            eirs[0],
            expected_eir_0,
        );
    }

    #[test]
    fn mshp_stage_heating_eirs_preserved_when_is_mini_split() {
        // When stage_heating_eirs is explicitly provided alongside is_mini_split=true,
        // the mini-split init path must NOT overwrite those EIRs with the
        // eir_part_load_benefit formula. The user's per-stage EIRs take precedence.
        const RATED_W: f64 = 10_000.0;

        let mut typed = mshp_typed_config(RATED_W);
        typed.common.stage_heating_eirs = Some(vec![0.20, 0.22, 0.23, 0.25]);
        let cfg = EquipmentConfig::from_typed(
            "mshp_explicit_eirs".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = MinisplitHeater::new(cfg.clone());
        let e = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &e).unwrap();

        let eirs = &eq.core.hvac.config.eir_by_stage;
        assert_eq!(
            eirs,
            &vec![0.20, 0.22, 0.23, 0.25],
            "explicit stage_heating_eirs must not be overwritten by mini-split init path",
        );
    }

    #[test]
    fn mshp_validate_rejects_min_compressor_fraction_out_of_range() {
        let mut cfg_below = mshp_typed_config(10_000.0);
        cfg_below.common.min_compressor_fraction = Some(0.05);
        let err = cfg_below.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("min_compressor_fraction must be in [0.1, 0.5]"),
            "validation must reject min_compressor_fraction < 0.1; got: {err}",
        );

        let mut cfg_above = mshp_typed_config(10_000.0);
        cfg_above.common.min_compressor_fraction = Some(0.55);
        let err = cfg_above.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("min_compressor_fraction must be in [0.1, 0.5]"),
            "validation must reject min_compressor_fraction > 0.5; got: {err}",
        );
    }

    #[test]
    fn mshp_validate_rejects_eir_part_load_benefit_out_of_range() {
        let mut cfg_below = mshp_typed_config(10_000.0);
        cfg_below.common.eir_part_load_benefit = Some(-0.1);
        let err = cfg_below.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("eir_part_load_benefit must be in [0.0, 1.0]"),
            "validation must reject eir_part_load_benefit < 0.0; got: {err}",
        );

        let mut cfg_above = mshp_typed_config(10_000.0);
        cfg_above.common.eir_part_load_benefit = Some(1.5);
        let err = cfg_above.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("eir_part_load_benefit must be in [0.0, 1.0]"),
            "validation must reject eir_part_load_benefit > 1.0; got: {err}",
        );
    }

    fn add_identity_biquadratic_curves(cfg: &mut EquipmentConfig) {
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
    }

    fn heater_config() -> EquipmentConfig {
        heater_config_with(|_| {})
    }

    fn heater_config_with(mutator: impl FnOnce(&mut HeatPumpHeaterConfig)) -> EquipmentConfig {
        let mut typed = heater_typed_config();
        mutator(&mut typed);
        let mut cfg =
            EquipmentConfig::from_typed("HP Heater".to_string(), "ASHP Heater".to_string(), typed)
                .unwrap();
        add_identity_biquadratic_curves(&mut cfg);
        cfg
    }

    fn env_at(zone_temp_c: f64, outdoor_c: f64, outdoor_w: f64, seconds: i64) -> EnvironmentState {
        let mut e = env(zone_temp_c, outdoor_c, outdoor_w);
        e.current_time += ChronoDuration::seconds(seconds);
        e
    }

    /// The heater core keeps its own raw-store arm — a third distinct
    /// match, not the AC core's and not the shared heating helpers — so it
    /// is the one arm family the class fix's per-arm tests never drove.
    /// Pin that the `Equipment` trait's gated boundary fronts it: every
    /// out-of-domain value the central validator rejects must be refused
    /// on the unchecked path too.
    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        use hares_types::ControlSignal;

        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &environment).unwrap();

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
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: None,
                    deadband_c: Some(100.0),
                },
                "deadband",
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

    /// `resolved_zip` on an ASHP heater reports the primary (compressor)
    /// component's Rule R1 ZIP: class default pf 0.84 with the real side
    /// forced to constant power.
    #[test]
    fn resolved_zip_reports_compressor_class_default_pf() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &environment).unwrap();

        let zip = eq.resolved_zip().expect("ASHP heater exposes a ZIP");
        assert_eq!(zip.pf, 0.84);
        assert!(zip.real_power_zip_applies);
        // The published coefficients are the ASHP Heater class row's own
        // (the row's real polynomial scales the compressor's draw at the
        // bus voltage through the recorded deep-sag form).
        let class_row = hares_physics::zip::zip_defaults_for_class("ASHP Heater").expect("row");
        assert_eq!(
            (zip.zp, zip.ip, zip.pp),
            (class_row.zp, class_row.ip, class_row.pp)
        );
        assert_eq!(
            (zip.zq, zip.iq, zip.pq),
            (class_row.zq, class_row.iq, class_row.pq)
        );
    }

    /// A user `"zip"` sidecar override retargets the primary (compressor)
    /// component and is visible through `resolved_zip`.
    #[test]
    fn resolved_zip_reflects_user_zip_override() {
        let mut cfg = heater_config();
        cfg.zip = Some(hares_physics::zip::ZipLoad::reactive_only(
            14.78, -23.71, 9.93, 0.9,
        ));
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &environment).unwrap();

        let zip = eq.resolved_zip().expect("ASHP heater exposes a ZIP");
        assert_eq!(zip.pf, 0.9);
        assert_eq!((zip.zp, zip.ip, zip.pp), (0.0, 0.0, 1.0));
    }

    #[test]
    fn er_hard_lockout_defaults_to_ochre_parity_zero() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &environment).unwrap();

        assert_eq!(eq.core.er_hard_lockout_time_s, 0.0);
    }

    #[test]
    fn er_hard_lockout_uses_explicit_config_value() {
        let cfg = heater_config_with(|typed| typed.er_hard_lockout_time_s = Some(300.0));
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &environment).unwrap();

        assert_eq!(eq.core.er_hard_lockout_time_s, 300.0);
    }

    #[test]
    fn defrost_trips_in_cold_conditions() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(18.0, 0.0, 0.005);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(eq.telemetry().get(tk::DEFROST_ACTIVE), Some(1.0));
    }

    /// Grid outage (de-energized bus): compressor, ER backup, and blower
    /// have no supply — heating is forced off at the control level (zero
    /// draw, zero delivered heat, even against a heating call and an active
    /// ModeOverride). Islanded homes (bus held at nominal by a backup
    /// source) keep heating; control resumes on restoration.
    #[test]
    fn grid_outage_forces_heat_pump_off_and_islanded_home_keeps_heating() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let env_cold = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &env_cold).unwrap();

        // Baseline: zone below setpoint → heat pump runs and delivers heat.
        eq.update_control(&env_cold);
        let mut baseline_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_cold, Duration::from_secs(60), &mut baseline_ports)
            .unwrap();
        assert!(
            baseline_ports.electrical.load_power_w > 0.0,
            "baseline heating draws power"
        );
        assert!(
            baseline_ports.thermal[0].sensible_gain_w > 0.0,
            "baseline heating delivers heat"
        );

        // Utility outage: forced off even with a ModeOverride forcing heat.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHP,
        })
        .unwrap();
        let mut env_outage = env(18.0, 0.0, 0.003);
        env_outage.grid.voltage_pu = 0.0;
        assert_eq!(eq.update_control(&env_outage), OperatingMode::Off);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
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
            "no delivered heat during outage"
        );

        // Islanded: bus energized by a backup source → override + thermostat
        // control proceed normally and heat is delivered again. Time advances
        // past the compressor min-off window (off-timers keep running during
        // the outage, WH precedent).
        let mut env_islanded = env_at(18.0, 0.0, 0.003, 1_800);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        eq.update_control(&env_islanded);
        let mut island_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_islanded, Duration::from_secs(60), &mut island_ports)
            .unwrap();
        assert!(
            island_ports.thermal[0].sensible_gain_w > 0.0,
            "islanded home keeps heating"
        );

        // Restoration: heating resumes.
        let env_restored = env_at(18.0, 0.0, 0.003, 3_600);
        eq.update_control(&env_restored);
        let mut restored_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_restored, Duration::from_secs(60), &mut restored_ports)
            .unwrap();
        assert!(
            restored_ports.thermal[0].sensible_gain_w > 0.0,
            "heating resumes after restoration"
        );
    }

    #[test]
    fn no_defrost_when_warm() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(18.0, 10.0, 0.005);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(eq.telemetry().get(tk::DEFROST_ACTIVE), Some(0.0));
    }

    /// Defrost, applied-power, and FSM telemetry from one `ASHPHeater` step.
    struct DefrostStepOutput {
        active: f64,
        time_fraction: f64,
        extra_power_w: f64,
        q_w: f64,
        capacity_multiplier: f64,
        part_load_ratio: f64,
        runtime_fraction: f64,
        electric_w: f64,
        hp_capacity_w: f64,
        cycle_state: f64,
        accumulated_frost_s: f64,
        elapsed_s: f64,
    }

    impl DefrostStepOutput {
        fn from_telemetry(tel: &hares_types::Telemetry) -> Self {
            Self {
                active: tel.get(tk::DEFROST_ACTIVE).unwrap_or(0.0),
                time_fraction: tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0),
                extra_power_w: tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0),
                q_w: tel.get(tk::DEFROST_Q_W).unwrap_or(0.0),
                capacity_multiplier: tel.get(tk::DEFROST_CAPACITY_MULTIPLIER).unwrap_or(0.0),
                part_load_ratio: tel.get(tk::PART_LOAD_RATIO).unwrap_or(0.0),
                runtime_fraction: tel.get(tk::RUNTIME_FRACTION).unwrap_or(0.0),
                electric_w: tel.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                hp_capacity_w: tel.get(tk::HP_CAPACITY_W).unwrap_or(0.0),
                cycle_state: tel.get(tk::DEFROST_CYCLE_STATE).unwrap_or(0.0),
                accumulated_frost_s: tel.get(tk::DEFROST_ACCUMULATED_FROST_S).unwrap_or(0.0),
                elapsed_s: tel.get(tk::DEFROST_ELAPSED_S).unwrap_or(0.0),
            }
        }

        fn bits(&self) -> [u64; 11] {
            [
                self.active.to_bits(),
                self.time_fraction.to_bits(),
                self.q_w.to_bits(),
                self.capacity_multiplier.to_bits(),
                self.extra_power_w.to_bits(),
                self.electric_w.to_bits(),
                self.hp_capacity_w.to_bits(),
                self.cycle_state.to_bits(),
                self.accumulated_frost_s.to_bits(),
                self.elapsed_s.to_bits(),
                self.part_load_ratio.to_bits(),
            ]
        }
    }

    fn defrost_step_output(
        cfg: &EquipmentConfig,
        environment: &EnvironmentState,
        dt: Duration,
    ) -> DefrostStepOutput {
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(cfg, environment).unwrap();
        eq.update_control(environment);
        eq.step(environment, dt, &mut ports).unwrap();
        DefrostStepOutput::from_telemetry(eq.telemetry())
    }

    /// The direct defrost model over the same inputs the production step hands
    /// it, so a parity assertion compares the wiring rather than re-deriving
    /// the multipliers.
    fn direct_defrost_reference(
        defrost: &DefrostConfig,
        environment: &EnvironmentState,
        inlet_wb_c: f64,
        rated_capacity_w: f64,
        current_capacity_w: f64,
        runtime_fraction: f64,
    ) -> DefrostResult {
        evaluate_defrost(
            defrost,
            DefrostInputs {
                outdoor_db_c: environment.weather.outdoor_temp_c,
                outdoor_humidity_ratio: environment.weather.outdoor_humidity_ratio,
                pressure_pa: environment.weather.pressure_pa(),
                inlet_wb_c: Some(inlet_wb_c),
                rated_capacity_w,
                current_capacity_w,
                runtime_fraction,
            },
        )
        .expect("the direct reference supplies every required defrost input")
    }

    fn timed_reverse_cycle_eir_defrost_config() -> DefrostConfig {
        DefrostConfig {
            control: DefrostControl::Timed,
            strategy: DefrostStrategy::ReverseCycle,
            defrost_time_fraction: 0.05,
            max_oat_defrost_c: 4.4445,
            defrost_eir_coeffs: Some([0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
            ..DefrostConfig::on_demand(1.0, 0.0)
        }
    }

    /// The `Timed + ReverseCycle + EIR` production path must hand the defrost
    /// model exactly what a direct `evaluate_defrost` call sees: the zone
    /// wet-bulb computed lazily once per step, the rated capacity, and the
    /// runtime fraction. Each case's output is compared bit-for-bit against
    /// that direct reference at both the fine (60 s) and coarse (900 s)
    /// The coarse step has no discrete event to resolve, so it applies the
    /// continuous model verbatim; the fine step's Accumulating phase carries no
    /// average defrost power and de-averages the capacity multiplier (removing
    /// `(1 - time_fraction)` for Timed and using the bare 0.875 frost derate
    /// for OnDemand) because the FSM's events own the defrost duty.
    #[test]
    fn defrost_output_matches_the_direct_model_at_fine_and_coarse_steps() {
        let timed = timed_reverse_cycle_eir_defrost_config();
        let on_demand = DefrostConfig::on_demand(1.0, 0.0);
        // (label, defrost config, discrete-Accumulating capacity multiplier,
        // reference bits at 60 s and 900 s)
        let cases = [
            (
                "Timed + ReverseCycle + EIR",
                timed,
                None,
                [
                    [
                        0x3ff0_0000_0000_0000,
                        0x3fa9_9999_9999_999a,
                        0x4048_0b0f_255a_da55,
                        0x3fe1_153b_b37c_1acf,
                        0x0000_0000_0000_0000,
                        0x40a2_d8d0_a2d7_948b,
                        0x40b0_7ea6_2efc_7c79,
                        0x0000_0000_0000_0000,
                        0x4008_0000_0000_0000,
                        0x0000_0000_0000_0000,
                        0x3ff0_0000_0000_0000,
                    ],
                    [
                        0x3ff0_0000_0000_0000,
                        0x3fa9_9999_9999_999a,
                        0x4048_0b0f_255a_da55,
                        0x3fe0_3a92_50e9_1978,
                        0x40b7_e7fa_dcfc_a371,
                        0x40c0_7526_0702_8475,
                        0x40af_5239_8971_da55,
                        0x0000_0000_0000_0000,
                        0x0000_0000_0000_0000,
                        0x0000_0000_0000_0000,
                        0x3ff0_0000_0000_0000,
                    ],
                ],
            ),
            (
                "OnDemand",
                on_demand,
                Some(DEFROST_CAPACITY_MULTIPLIER_BASE),
                [
                    [
                        0x3ff0_0000_0000_0000,
                        0x3fca_5373_f11c_5267,
                        0x4068_b99c_212c_222e,
                        0x3fec_0000_0000_0000,
                        0x0000_0000_0000_0000,
                        0x40a5_f252_4ba1_c046,
                        0x40ba_9233_1ef6_9eef,
                        0x0000_0000_0000_0000,
                        0x4028_ae3c_b20a_8d41,
                        0x0000_0000_0000_0000,
                        0x3ff0_0000_0000_0000,
                    ],
                    [
                        0x3ff0_0000_0000_0000,
                        0x3fca_5373_f11c_5267,
                        0x4068_b99c_212c_222e,
                        0x3fe6_3dbe_a341_cdf9,
                        0x406e_e94e_9c01_0d47,
                        0x40a3_d4e8_e36b_c02a,
                        0x40b4_f27f_4a64_e214,
                        0x0000_0000_0000_0000,
                        0x0000_0000_0000_0000,
                        0x0000_0000_0000_0000,
                        0x3ff0_0000_0000_0000,
                    ],
                ],
            ),
        ];
        let environment = env(20.0, -5.0, 0.005);
        let inlet_wb_c = hares_physics::psychrometrics::zone_wet_bulb_c(
            &environment.zones[0],
            environment.weather.pressure_pa(),
        );
        // `heating_capacity_w: Some(8_000.0)`: the last ladder stage is the
        // rated capacity `compute_step` passes to the defrost model.
        let rated_capacity_w = 8_000.0;

        for (label, defrost, discrete_multiplier, reference_steps) in cases {
            let cfg = heater_config_with(move |typed| typed.defrost = defrost);
            for ((dt, discrete_accumulating), expected_bits) in [
                (Duration::from_secs(60), true),
                (Duration::from_secs(900), false),
            ]
            .into_iter()
            .zip(reference_steps)
            {
                let out = defrost_step_output(&cfg, &environment, dt);
                // With identity curves and the default capacity fraction, the
                // pre-defrost capacity the model sees is rated * part-load ratio.
                let current_capacity_w = rated_capacity_w * out.part_load_ratio;
                let reference = direct_defrost_reference(
                    &defrost,
                    &environment,
                    inlet_wb_c,
                    rated_capacity_w,
                    current_capacity_w,
                    out.runtime_fraction,
                );

                assert_eq!(
                    out.active.to_bits(),
                    1.0_f64.to_bits(),
                    "{label}: defrost must be active at -5 C OAT (dt={dt:?})"
                );
                assert_eq!(
                    out.time_fraction.to_bits(),
                    reference.time_fraction.to_bits(),
                    "{label}: time fraction must match the direct model (dt={dt:?})"
                );
                assert_eq!(
                    out.q_w.to_bits(),
                    reference.q_defrost_w.to_bits(),
                    "{label}: q_defrost must match the direct model (dt={dt:?})"
                );
                let expected_capacity_multiplier = if discrete_accumulating {
                    discrete_multiplier.unwrap_or_else(|| {
                        (reference.capacity_multiplier / (1.0 - reference.time_fraction))
                            .clamp(0.0, 1.0)
                    })
                } else {
                    reference.capacity_multiplier
                };
                assert_eq!(
                    out.capacity_multiplier.to_bits(),
                    expected_capacity_multiplier.to_bits(),
                    "{label}: capacity multiplier must match the documented model (dt={dt:?})"
                );
                let expected_extra_power_w = if discrete_accumulating {
                    0.0
                } else {
                    reference.extra_power_w
                };
                assert_eq!(
                    out.extra_power_w.to_bits(),
                    expected_extra_power_w.to_bits(),
                    "{label}: defrost power must match the documented model (dt={dt:?})"
                );

                // Pin the complete stepped result (including applied heat,
                // power, and visible FSM state) to exact bit patterns for the
                // current unified defrost model. The direct-model assertions
                // above alone would not catch a shared numerical drift.
                assert_eq!(
                    out.bits(),
                    expected_bits,
                    "{label}: stepped defrost output must match the pinned reference bit-for-bit \
                     (dt={dt:?})"
                );
            }
        }
    }

    /// The first fine-step Timed + ReverseCycle + EIR event must retain the
    /// reference transition timing and event output. This reaches the
    /// Defrosting branch, where the shared wet-bulb affects the concentrated
    /// event power; the Accumulating cases above carry no average event draw.
    #[test]
    fn timed_reverse_cycle_eir_event_matches_reference_bit_for_bit() {
        let cfg = heater_config_with(|typed| {
            typed.defrost = timed_reverse_cycle_eir_defrost_config();
        });
        let environment = env(20.0, -5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();

        let mut event = None;
        for step in 0..200 {
            ports.zero();
            eq.update_control(&environment);
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            if eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0) {
                event = Some(step);
                break;
            }
        }
        assert_eq!(
            event,
            Some(66),
            "the first defrost event must begin on the reference step"
        );

        let actual_bits = DefrostStepOutput::from_telemetry(eq.telemetry()).bits();
        let expected_bits = [
            0x3ff0_0000_0000_0000,
            0x3ff0_0000_0000_0000,
            0x0000_0000_0000_0000,
            0x0000_0000_0000_0000,
            0x40fd_e1f9_943b_cc4d,
            0x40fd_f423_30d6_4af3,
            0x0000_0000_0000_0000,
            0x3ff0_0000_0000_0000,
            0x4069_2000_0000_0000,
            0x0000_0000_0000_0000,
            0x3ff0_0000_0000_0000,
        ];
        assert_eq!(
            actual_bits, expected_bits,
            "the wet-bulb optimization must preserve the reference defrost event bit-for-bit"
        );
    }

    /// At a step longer than the discrete cycle duration the event cannot be
    /// resolved, so the FSM stays dormant: no pre-step evaluation and no
    /// `advance`. Many coarse steps in frost-favouring weather must leave the
    /// tracker untouched while the continuous model keeps the penalty active.
    #[test]
    fn coarse_step_keeps_the_discrete_defrost_fsm_dormant() {
        let cfg = heater_config();
        let environment = env(18.0, -5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        for _ in 0..3 {
            eq.update_control(&environment);
            eq.step(&environment, Duration::from_secs(900), &mut ports)
                .unwrap();
            ports.zero();
        }
        assert_eq!(
            eq.telemetry().get(tk::DEFROST_CYCLE_STATE),
            Some(0.0),
            "the FSM must stay in Accumulating at a step it cannot resolve"
        );
        assert_eq!(
            eq.telemetry().get(tk::DEFROST_ACCUMULATED_FROST_S),
            Some(0.0),
            "a dormant FSM must not accumulate frost"
        );
        assert_eq!(
            eq.telemetry().get(tk::DEFROST_ACTIVE),
            Some(1.0),
            "the continuous model still applies the defrost penalty at coarse steps"
        );
    }

    /// The `Timed + ReverseCycle + EIR` path reads the zone wet-bulb: a wetter
    /// zone must raise the EIR-curve defrost power, and both runs must complete
    /// (the lazily computed value satisfies the curve rather than tripping the
    /// fail-closed path). The coarse step is used because the fine step's
    /// discrete Accumulating phase carries no average defrost power to compare.
    #[test]
    fn timed_reverse_cycle_eir_reads_the_zone_wet_bulb() {
        let cfg = heater_config_with(|typed| {
            typed.defrost = timed_reverse_cycle_eir_defrost_config();
        });
        let dry = env(20.0, -5.0, 0.005);
        let mut humid = env(20.0, -5.0, 0.005);
        humid.zones[0].humidity_ratio = 0.013;

        let dry_power = defrost_step_output(&cfg, &dry, Duration::from_secs(900)).extra_power_w;
        let humid_power = defrost_step_output(&cfg, &humid, Duration::from_secs(900)).extra_power_w;
        assert!(
            humid_power > dry_power,
            "a wetter zone must raise the EIR-curve defrost power: \
             dry={dry_power}, humid={humid_power}"
        );
    }

    /// Reactive-power contract for the ASHP heater: per-component Q
    /// (compressor pf 0.84, fan pf 0.87; ER/pan resistive Q=0), REACTIVE
    /// declared, and port/CoreOutput/telemetry agree bit-for-bit.
    /// Off ⇒ Q == 0.
    #[test]
    fn heating_reactive_power_pf_and_channels_agree() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 10.0, 0.005);
        eq.init(&cfg, &environment).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "ASHP heater must declare REACTIVE"
        );
        assert_eq!(eq.core.zip.pf, 0.84, "class default compressor pf");
        assert_eq!(
            eq.core.fan_zip,
            crate::hvac::reactive::FAN_MOTOR_ZIP,
            "fan component uses the FAN motor ZIP"
        );
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let p_w = ports.electrical.load_power_w;
        assert!(p_w > 0.0, "heating call must draw real power");
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).expect("compressor");
        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
        assert!(compressor_w > 0.0 && fan_w > 0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ER_KW),
            Some(0.0),
            "precondition: ER backup must be off in this HP-only step"
        );
        let q = ports.electrical.reactive_power_var;
        // Per-component: Q = P_comp·tan(acos(0.84)) + P_fan·tan(acos(0.87)).
        // No ER, pan heater, or pump draw in this mild-weather HP-only step.
        let expected = compressor_w * 0.84_f64.acos().tan() + fan_w * 0.87_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-9,
            "per-component Q must be comp·tan(acos(0.84)) + fan·tan(acos(0.87)): \
             q={q}, expected={expected}"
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

        // Off case: zone in the deadband (23 °C, between heating 21+1 and
        // cooling 26−1) ⇒ no heating call ⇒ Q == 0.
        let off_env = env(23.0, 10.0, 0.005);
        eq.update_control(&off_env);
        let mut off_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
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

    /// The secondary fan override reaches the heater's reactive sum without
    /// retargeting the compressor's primary component.
    #[test]
    fn secondary_pf_fan_override_changes_the_fan_reactive_share() {
        let cfg = heater_config_with(|typed| {
            typed.common.secondary_pf = Some(crate::SecondaryMotorPfConfig {
                fan: Some(0.5),
                pump: None,
            });
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 10.0, 0.005);
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).expect("compressor");
        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
        assert!(compressor_w > 0.0 && fan_w > 0.0);
        let expected = compressor_w * 0.84_f64.acos().tan() + fan_w * 0.5_f64.acos().tan();
        assert!(
            (ports.electrical.reactive_power_var - expected).abs() < 1e-9,
            "Q must use compressor pf 0.84 and overridden fan pf 0.5: {}",
            ports.electrical.reactive_power_var
        );
    }

    /// A ground-source heater applies the pump override to its real loop-pump
    /// contribution while leaving the fan and compressor at their defaults.
    #[test]
    fn secondary_pf_pump_override_changes_the_ground_loop_reactive_share() {
        let mut typed = gshp_typed_config();
        typed.common.secondary_pf = Some(crate::SecondaryMotorPfConfig {
            fan: None,
            pump: Some(0.5),
        });
        let cfg = EquipmentConfig::from_typed(
            "gshp_secondary_pf".to_string(),
            "GSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = GshpHeater::new(cfg.clone());
        let environment = env(18.0, 10.0, 0.005);
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).expect("compressor");
        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
        let pump_w = eq.telemetry().get(tk::PUMP_POWER_KW).expect("pump");
        assert!(compressor_w > 0.0 && fan_w > 0.0 && pump_w > 0.0);
        let expected = compressor_w * 0.84_f64.acos().tan()
            + fan_w * 0.87_f64.acos().tan()
            + pump_w * 0.5_f64.acos().tan();
        assert!(
            (ports.electrical.reactive_power_var - expected).abs() < 1e-9,
            "Q must use the overridden loop-pump pf 0.5: {}",
            ports.electrical.reactive_power_var
        );
    }

    /// A dual-fuel heat pump (combustion backup) burns backup fuel while the
    /// burner runs, and the core output's fuel flow must then be a declared
    /// capability carrying `Some` on every step: burning steps carry the
    /// consumption, idle steps carry `Some(0.0)`, so
    /// `validate_core_contract` accepts both against a static FUEL
    /// declaration. Electric-backup units never publish a fuel flow and
    /// declare no FUEL.
    #[test]
    fn dual_fuel_backup_core_output_declares_its_fuel_flow() {
        let cfg = heater_config_with(|typed| {
            typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let cold = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &cold).unwrap();

        // Burner step: the solver request exceeds compressor capacity, so
        // the backup burner engages alongside the compressor and the fuel
        // flow is nonzero.
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 12_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&cold);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&cold, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(0.0) > 0.0,
            "cold step with a gas backup must burn fuel"
        );
        let co = eq.core_output();
        match co.flows.fuel_w {
            Some(fuel) => assert!(
                fuel.consumption_w > 0.0,
                "burning step must carry a positive fuel consumption"
            ),
            None => panic!("burning step must publish flows.fuel_w"),
        }
        hares_types::validate_core_contract(eq.descriptor(), co, &mut Vec::new())
            .expect("burning step's core output must satisfy the contract with FUEL declared");

        // Idle step: zone in the deadband ⇒ no call ⇒ no burn, and the
        // declared FUEL capability is still satisfied by Some(0.0).
        let warm = env(23.0, 10.0, 0.005);
        eq.update_control(&warm);
        let mut idle_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&warm, Duration::from_secs(60), &mut idle_ports)
            .unwrap();
        let idle_co = eq.core_output();
        assert_eq!(
            idle_co.flows.fuel_w.map(|f| f.consumption_w),
            Some(0.0),
            "idle step of a dual-fuel unit carries a zero fuel flow, not None"
        );
        hares_types::validate_core_contract(eq.descriptor(), idle_co, &mut Vec::new())
            .expect("idle step's core output must satisfy the contract with FUEL declared");
    }

    /// The FUEL capability follows the config `init` applies, not the one
    /// the constructor saw: assembly re-initialises equipment with the
    /// override-merged config, so a backup fuel changed by an override
    /// must change the declaration in both directions.
    #[test]
    fn fuel_capability_follows_the_config_init_applies() {
        let electric = heater_config_with(|typed| {
            typed.common.backup_fuel = Some(hares_types::FuelType::Electric);
        });
        let gas = heater_config_with(|typed| {
            typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
        });
        let cold = env(18.0, 0.0, 0.003);
        let declares_fuel = |eq: &ASHPHeater| {
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::FUEL)
        };

        let mut to_gas = ASHPHeater::new(electric.clone());
        to_gas.init(&gas, &cold).unwrap();
        assert!(
            declares_fuel(&to_gas),
            "a gas backup applied at init must declare FUEL"
        );

        let mut to_electric = ASHPHeater::new(gas);
        to_electric.init(&electric, &cold).unwrap();
        assert!(
            !declares_fuel(&to_electric),
            "an electric backup applied at init must not declare FUEL"
        );
    }

    /// An electric-backup heat pump never publishes a fuel flow and declares
    /// no FUEL capability: the backup's draw is electric, and a FUEL
    /// declaration against an always-None flow would fail the contract the
    /// other way.
    #[test]
    fn electric_backup_heater_declares_no_fuel_capability() {
        let cfg = heater_config_with(|typed| {
            typed.common.backup_fuel = Some(hares_types::FuelType::Electric);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let cold = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &cold).unwrap();
        eq.update_control(&cold);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&cold, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            !eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::FUEL),
            "electric backup must not declare FUEL"
        );
        assert!(
            eq.core_output().flows.fuel_w.is_none(),
            "electric backup must not publish a fuel flow"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("electric-backup core output must satisfy the contract");
    }

    /// Compressor-only operation (fan power configured to zero, no ER/pan/
    /// pump): Q/P must equal tan(acos(0.84)) — the pure compressor arm of the
    /// per-component model.
    #[test]
    fn compressor_only_reactive_q_over_p_is_tan_acos_084() {
        let cfg = heater_config_with(|typed| {
            typed.common.fan_power_w = Some(0.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 10.0, 0.005);
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let p_w = ports.electrical.load_power_w;
        assert!(p_w > 0.0, "heating call must draw real power");
        assert_eq!(eq.telemetry().get(tk::FAN_KW), Some(0.0), "fan must be 0");
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ER_KW),
            Some(0.0),
            "ER must be off"
        );
        let q = ports.electrical.reactive_power_var;
        let expected = p_w * 0.84_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-9,
            "compressor-only Q/P must equal tan(acos(0.84)): q={q}, expected={expected}"
        );
    }

    /// ER-backup-active rows must exclude the resistive ER wattage from Q:
    /// with HP + ER forced on, Q = comp·tan(acos(0.84)) + fan·tan(acos(0.87))
    /// and NOT total·tan(acos(0.84)) — the old folded pf fabricated
    /// ~0.646·P_ER of phantom kvar during backup events.
    #[test]
    fn er_backup_active_reactive_excludes_er_wattage() {
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(10_000.0);
            typed.common.backup_eir = Some(1.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(15.0, 2.0, 0.003);
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .expect("mode override accepted");
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 30_000.0,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&environment);
        assert_eq!(mode, OperatingMode::HeatingHPAndER);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).expect("compressor");
        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
        let er_w = eq.telemetry().get(tk::BACKUP_ER_KW).expect("er");
        assert!(compressor_w > 0.0, "compressor must run");
        assert!(er_w > 5.0, "ER element must draw its rated ~10 kW");
        let p_w = ports.electrical.load_power_w;
        assert!(
            (p_w - (compressor_w + fan_w + er_w)).abs() < 1e-9,
            "port draw must be the component sum: p={p_w}, \
             comp={compressor_w} fan={fan_w} er={er_w}"
        );

        let q = ports.electrical.reactive_power_var;
        let expected = compressor_w * 0.84_f64.acos().tan() + fan_w * 0.87_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-9,
            "Q must exclude ER wattage: q={q}, expected={expected}"
        );
        let phantom_blend = p_w * 0.84_f64.acos().tan();
        assert!(
            q < phantom_blend - er_w * 0.84_f64.acos().tan() + 1e-9,
            "per-component Q ({q}) must drop the ~0.646·P_ER phantom kvar \
             relative to the folded blend ({phantom_blend})"
        );
    }

    /// ER-only mode (HP locked out): the blower still runs, so Q is exactly
    /// the fan component — fan·tan(acos(0.87)) — while the resistive ER
    /// element contributes zero.
    #[test]
    fn er_only_mode_reactive_is_fan_component_only() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        // OAT 0 °C: below hp_lockout (10 °C) and below the ER OAT lockout.
        let environment = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&environment);
        assert_eq!(mode, OperatingMode::HeatingER, "HP must be locked out");
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
        let er_w = eq.telemetry().get(tk::BACKUP_ER_KW).expect("er");
        assert_eq!(
            eq.telemetry().get(tk::COMPRESSOR_KW),
            Some(0.0),
            "compressor must be off in ER-only mode"
        );
        assert!(fan_w > 0.0, "blower must run in ER-only mode");
        assert!(er_w > 0.0, "ER element must draw power");
        let q = ports.electrical.reactive_power_var;
        let expected = fan_w * 0.87_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-12,
            "ER-only Q must be the fan component alone: q={q}, expected={expected}"
        );
    }

    /// Rule R1 regression: the power factor affects only Q. Twin instances —
    /// one with the class pf 0.84, one with a constant-power sidecar override
    /// (pf 0 sentinel) — must produce bit-identical real power at every step
    /// and voltage.
    #[test]
    fn heating_real_power_follows_the_row_and_reactive_follows_pf() {
        let config_pf = heater_config();
        let mut config_nopf = config_pf.clone();
        config_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let mut eq_pf = ASHPHeater::new(config_pf.clone());
        let mut eq_nopf = ASHPHeater::new(config_nopf.clone());
        let mut environment = env(18.0, 10.0, 0.005);
        eq_pf.init(&config_pf, &environment).unwrap();
        eq_nopf.init(&config_nopf, &environment).unwrap();

        let mut any_reactive = false;
        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            environment.grid.voltage_pu = *v;
            eq_pf.update_control(&environment);
            eq_nopf.update_control(&environment);
            let mut ports_pf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let mut ports_nopf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq_pf
                .step(&environment, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&environment, Duration::from_secs(60), &mut ports_nopf)
                .unwrap();
            // The recorded deep-sag decision: the pf twin's draw evaluates
            // its row's real polynomial at the ACTUAL bus voltage, so the
            // twins agree bitwise at the reference voltage (the exact
            // identity) and the row's response leaves the constant-power
            // twin's flat line off it.
            if *v == 1.0 {
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): at the reference voltage the twins must agree bitwise"
                );
            } else {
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
            environment.current_time += ChronoDuration::minutes(1);
        }
        assert!(
            any_reactive,
            "the pf 0.84 twin must produce reactive power while heating"
        );
    }

    #[test]
    fn typed_heating_eir_is_used() {
        let cfg = heater_config_with(|typed| {
            typed.common.heating_eir = Some(0.401);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env(18.0, 0.0, 0.003)).unwrap();
        let eir = eq.core.hvac.config.eir_by_stage[0];
        assert!(
            (eir - 0.401).abs() < 0.01,
            "typed heating_eir=0.401 must be used directly, got {eir}"
        );
    }

    /// The reported nominal draw is the reference-voltage draw the stepping
    /// engine takes for the same operating state: the components' pre-scaling
    /// sum, exactly the combined electric draw `step()` reports at the
    /// reference voltage. The declared load fraction no longer scales either
    /// side, so the metered draw and the reported base agree at every
    /// fraction. The hand computation: the compressor follows the unit row
    /// (0.72 x 0.25 - 0.98 x 0.5 + 1.26 = 0.95 at 0.5 pu), the blower the
    /// fan row (0.26 x 0.25 + 0.9 x 0.5 - 0.16 = 0.355), and both take
    /// exactly their nominal draw at the reference voltage.
    #[test]
    fn reported_nominal_draw_equals_the_reference_step_draw() {
        let cfg = heater_config_with(|typed| {
            typed.common.fraction_heating_load_served = Some(0.5);
        });
        let environment = env(18.0, 10.0, 0.005);

        let run = |voltage_pu: f64| -> ASHPHeater {
            let mut env_run = env(18.0, 10.0, 0.005);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.update_control(&env_run);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq
        };
        let draw = |eq: &ASHPHeater| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the heater must report its draw, got {other:?}"),
        };

        let nominal_unit = run(1.0);
        let sag_unit = run(0.5);
        let nominal_step_w = draw(&nominal_unit);
        assert!(nominal_step_w > 0.0, "fixture: the heater must run");
        assert_eq!(
            nominal_unit.core.hvac.config.space_fraction, 0.5,
            "fixture: the served fraction must reach the stepping config"
        );

        // The reference voltage evaluates every component multiplier at
        // exactly 1.0, so the step's own draw IS the reference draw, and the
        // reported base must be it.
        let reported_nominal = sag_unit
            .nominal_electric_draw_w()
            .expect("the stepped unit drew power");
        assert!(
            (reported_nominal - nominal_step_w).abs() < 1e-6 * nominal_step_w,
            "the reported nominal draw must be the metered reference draw \
             {nominal_step_w} (the components' pre-scaling sum), got {reported_nominal}"
        );

        // The assembled response: the components' own row evaluations over
        // their nominal draws.
        let component_w = |eq: &ASHPHeater, key: &str| {
            let w = eq.telemetry().get(key).unwrap_or(f64::NAN);
            assert!(w.is_finite(), "fixture: {key} must be finite");
            w
        };
        let hp_row = hares_physics::zip::zip_defaults_for_class("ASHP Heater").expect("row");
        let fan_row = hares_physics::zip::zip_defaults_for_class("Ventilation Fan").expect("row");
        let m_hp = hp_row.zp * 0.25 + hp_row.ip * 0.5 + hp_row.pp;
        let m_fan = fan_row.zp * 0.25 + fan_row.ip * 0.5 + fan_row.pp;
        assert!((m_hp - 0.95).abs() < 1e-12, "hand: {m_hp}");
        assert!((m_fan - 0.355).abs() < 1e-12, "hand: {m_fan}");
        let compressor_n = component_w(&nominal_unit, tk::COMPRESSOR_KW);
        let fan_n = component_w(&nominal_unit, tk::FAN_KW);
        assert!(compressor_n > 0.0, "fixture: the compressor must run");
        assert!(fan_n > 0.0, "fixture: the blower must draw");
        let expected_response = (compressor_n * m_hp + fan_n * m_fan) / (compressor_n + fan_n);
        let response = draw(&sag_unit) / reported_nominal;
        assert!(
            (response - expected_response).abs() < 1e-9,
            "the assembled response must be the components' own evaluations \
             over their nominal draws ({expected_response}), got {response}"
        );
    }

    // -----------------------------------------------------------------------
    // First-Law space-fraction conservation sweep
    //
    // Every heat-pump heater class serves the same extensive thermal surfaces
    // (ports, telemetry, CoreOutput) through one shared core, so one fixture
    // shape captures them all. The electrical, fuel, reactive, and submeter
    // inputs come from the same service boundary, and the nominal draw from
    // `compute_step`; the served thermal, defrost, and borehole locals are
    // resolved there too. The sweep proves every extensive channel delivers
    // the full nameplate at a positive declared fraction and the intensive COP
    // stays invariant.
    // -----------------------------------------------------------------------

    /// Build a heat-pump heater of `class` at the given served fraction with a
    /// ducted heating distribution where the class supports it (so the
    /// duct-zone `DuctLoss` surface is exercised) and a defrost-capable latent
    /// share. The `mutate` hook adds the backup composition a fixture needs.
    fn heat_pump_heater_at(
        class: &str,
        sf: f64,
        mutate: impl FnOnce(&mut HeatPumpHeaterConfig),
    ) -> EquipmentConfig {
        let mut typed = heater_typed_config();
        typed.common.fraction_heating_load_served = Some(sf);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.duct = crate::DuctConfig {
            dse_heat: Some(0.8),
            duct_zone_id: Some(2),
            ..Default::default()
        };
        // A sub-unity heating SHR makes reverse-cycle defrost leave a small
        // positive latent gain, so HEATING_LATENT_W is a live channel.
        typed.heating_shr = Some(0.9);
        mutate(&mut typed);
        let mut cfg = EquipmentConfig::from_typed(
            format!("{class} at fraction {sf}"),
            class.to_string(),
            typed,
        )
        .unwrap();
        add_identity_biquadratic_curves(&mut cfg);
        cfg.zone_capacitance_j_per_k = 7_200_000.0;
        cfg
    }

    fn ashp_heater_at(sf: f64) -> EquipmentConfig {
        heat_pump_heater_at("ASHP Heater", sf, |_| {})
    }

    fn mshp_heater_at(sf: f64) -> EquipmentConfig {
        heat_pump_heater_at("MSHP Heater", sf, |_| {})
    }

    fn gshp_heater_at(sf: f64) -> EquipmentConfig {
        heat_pump_heater_at("GSHP Heater", sf, |_| {})
    }

    fn wshp_heater_at(sf: f64) -> EquipmentConfig {
        heat_pump_heater_at("WSHP Heater", sf, |_| {})
    }

    fn ashp_heater_electric_backup_at(sf: f64) -> EquipmentConfig {
        heat_pump_heater_at("ASHP Heater", sf, |typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
        })
    }

    fn ashp_heater_gas_backup_at(sf: f64) -> EquipmentConfig {
        heat_pump_heater_at("ASHP Heater", sf, |typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
        })
    }

    /// One heater step's served extensive channels and intensive outcomes.
    struct HeaterStepSample {
        channels: Vec<(&'static str, f64)>,
        intensive_channels: Vec<(&'static str, f64)>,
        /// `(zone, sensible_gain_w, latent_gain_w)` for every thermal port the
        /// step wrote, so a ducted unit's conditioned and duct-zone `DuctLoss`
        /// surfaces are each covered.
        thermal_ports: Vec<(ZoneId, f64, f64)>,
        core_thermal_w: f64,
        cop: Option<f64>,
        mode: Option<OperatingMode>,
        /// The served compressor draw minus the served capacity: the quantity a
        /// GSHP records as ground extraction. The air-source variants compute
        /// the same difference but do not record it.
        borehole_heat_w: f64,
    }

    fn sample_heater_step(
        eq: &mut dyn Equipment,
        environment: &EnvironmentState,
        request_w: f64,
    ) -> HeaterStepSample {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .expect("ideal-capacity control accepted");
        eq.update_control(environment);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(environment, Duration::from_secs(900), &mut ports)
            .expect("the heating step runs");
        let tel = eq.telemetry();
        let thermal_ports = ports
            .thermal
            .iter()
            .map(|t| (t.zone, t.sensible_gain_w, t.latent_gain_w))
            .collect();
        let co = eq.core_output();
        hares_types::validate_core_contract(eq.descriptor(), co, &mut Vec::new())
            .expect("a heating step's core output must satisfy the contract");
        let borehole_heat_w = -(tel.get(tk::HP_CAPACITY_W).unwrap_or(0.0)
            - tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0));
        let intensive_channels = [
            tk::CAP_RATIO,
            tk::CAP_RATIO_RAW,
            tk::EIR_RATIO,
            tk::ER_STAGES_ON,
            tk::DEFROST_ACTIVE,
            tk::DEFROST_TIME_FRACTION,
            tk::DEFROST_CAPACITY_MULTIPLIER,
            tk::DEFROST_CYCLE_STATE,
            tk::DEFROST_ACCUMULATED_FROST_S,
            tk::DEFROST_ELAPSED_S,
            tk::HEATING_SETPOINT_C,
            tk::COOLING_SETPOINT_C,
            tk::SCHEDULE_HEATING_SETPOINT_C,
            tk::SCHEDULE_COOLING_SETPOINT_C,
            tk::RUNTIME_HEATING_SETPOINT_C,
            tk::RUNTIME_COOLING_SETPOINT_C,
            tk::PART_LOAD_RATIO,
            tk::PART_LOAD_FACTOR,
            tk::RUNTIME_FRACTION,
            tk::SPEED_INDEX,
            tk::SPEED_FRAC,
        ]
        .into_iter()
        .map(|key| (key, tel.get(key).unwrap_or(0.0)))
        .collect();
        HeaterStepSample {
            channels: vec![
                (
                    "THERMAL_OUTPUT_W",
                    tel.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                ),
                ("HP_CAPACITY_W", tel.get(tk::HP_CAPACITY_W).unwrap_or(0.0)),
                ("ER_CAPACITY_W", tel.get(tk::ER_CAPACITY_W).unwrap_or(0.0)),
                (
                    "HEATING_LATENT_W",
                    tel.get(tk::HEATING_LATENT_W).unwrap_or(0.0),
                ),
                ("DEFROST_Q_W", tel.get(tk::DEFROST_Q_W).unwrap_or(0.0)),
                (
                    "DEFROST_EXTRA_POWER_W",
                    tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0),
                ),
                ("DUCT_LOSS_W", tel.get(tk::DUCT_LOSS_W).unwrap_or(0.0)),
                ("ELECTRIC_KW", tel.get(tk::ELECTRIC_KW).unwrap_or(0.0)),
                ("COMPRESSOR_KW", tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0)),
                ("FAN_KW", tel.get(tk::FAN_KW).unwrap_or(0.0)),
                ("PUMP_POWER_KW", tel.get(tk::PUMP_POWER_KW).unwrap_or(0.0)),
                ("BACKUP_ER_KW", tel.get(tk::BACKUP_ER_KW).unwrap_or(0.0)),
                ("PAN_HEATER_KW", tel.get(tk::PAN_HEATER_KW).unwrap_or(0.0)),
                ("MAIN_POWER_KW", tel.get(tk::MAIN_POWER_KW).unwrap_or(0.0)),
                ("FUEL_INPUT_W", tel.get(tk::FUEL_INPUT_W).unwrap_or(0.0)),
                ("PORT_FUEL_W", ports.fuel.get(hares_types::FuelType::Gas)),
                (
                    "CORE_FUEL_W",
                    co.flows
                        .fuel_w
                        .map(|fuel| fuel.consumption_w)
                        .unwrap_or(0.0),
                ),
                (
                    "REACTIVE_POWER_KVAR",
                    tel.get(tk::REACTIVE_POWER_KVAR).unwrap_or(0.0),
                ),
                (
                    "EBM_BASELINE_POWER_KW",
                    tel.get(tk::EBM_BASELINE_POWER_KW).unwrap_or(0.0),
                ),
                ("PORT_ELECTRIC_W", ports.electrical.net_active_w()),
                ("PORT_REACTIVE_VAR", ports.electrical.reactive_power_var),
                (
                    "CORE_ELECTRIC_W",
                    co.flows
                        .electric_w
                        .map(|power| power.net_consumption_w())
                        .unwrap_or(0.0),
                ),
                (
                    "CORE_REACTIVE_VAR",
                    co.flows.reactive_power_var.unwrap_or(0.0),
                ),
                (
                    "CORE_MAIN_POWER_W",
                    co.performance.main_power_w.unwrap_or(0.0),
                ),
                (
                    "NOMINAL_ELECTRIC_DRAW_W",
                    eq.nominal_electric_draw_w().unwrap_or(0.0),
                ),
            ],
            intensive_channels,
            thermal_ports,
            core_thermal_w: co.flows.thermal_output_w.unwrap_or(0.0),
            cop: co.performance.cop,
            mode: co.state.operating_mode,
            borehole_heat_w,
        }
    }

    fn heater_channel(sample: &HeaterStepSample, name: &str) -> f64 {
        sample
            .channels
            .iter()
            .find(|(channel_name, _)| *channel_name == name)
            .map(|(_, value)| *value)
            .unwrap_or_else(|| panic!("the sample must carry the {name} channel"))
    }

    /// Assert the declared load fraction no longer scales the served surface:
    /// a sample at `0 < sf <= 1.0` delivers the same extensive output as the
    /// `sf = 1.0` reference (up to 100 percent of the nameplate) with COP and
    /// the other intensive channels invariant, and a `sf == 0.0` sample
    /// resolves to `Standby` with no served output. Compressor
    /// RUNTIME_FRACTION is the reference value while the compressor runs and
    /// zero once a zero fraction resolves the step to Standby.
    fn assert_heating_delivers_full_nameplate(
        reference: &HeaterStepSample,
        sample: &HeaterStepSample,
        sf: f64,
        label: &str,
    ) {
        // The full-fraction reference must actually serve heat and draw power,
        // or the linear-scaling assertions would pass vacuously on all-zero
        // surfaces.
        assert!(
            heater_channel(reference, "THERMAL_OUTPUT_W") > 1.0,
            "{label}: the full-fraction reference must serve heat"
        );
        for name in [
            "HP_CAPACITY_W",
            "ELECTRIC_KW",
            "COMPRESSOR_KW",
            "FAN_KW",
            "MAIN_POWER_KW",
            "PORT_ELECTRIC_W",
            "PORT_REACTIVE_VAR",
            "CORE_ELECTRIC_W",
            "CORE_REACTIVE_VAR",
            "CORE_MAIN_POWER_W",
            "EBM_BASELINE_POWER_KW",
            "NOMINAL_ELECTRIC_DRAW_W",
        ] {
            let value = heater_channel(reference, name);
            assert!(
                value.abs() > 1e-6,
                "{label}: the full-fraction reference must exercise {name}, got {value}"
            );
        }
        assert!(
            reference.core_thermal_w > 1.0,
            "{label}: the full-fraction reference must deliver heat"
        );
        assert!(
            !reference.thermal_ports.is_empty()
                && reference
                    .thermal_ports
                    .iter()
                    .all(|(_, sensible, _)| sensible.abs() > 1.0),
            "{label}: every declared thermal port must carry the reference's sensible heat"
        );
        if heater_channel(reference, "DUCT_LOSS_W").abs() > 1e-6 {
            assert!(
                !reference.thermal_ports.is_empty(),
                "{label}: a ducted reference must carry its conditioned thermal port"
            );
        }
        if heater_channel(reference, "HEATING_LATENT_W").abs() > 1e-6 {
            assert!(
                reference
                    .thermal_ports
                    .iter()
                    .any(|(_, _, latent)| latent.abs() > 1e-6),
                "{label}: a live latent channel must also reach a thermal port"
            );
        }

        for ((name, reference_value), (_, value)) in reference.channels.iter().zip(&sample.channels)
        {
            let expected = if sf > 0.0 { *reference_value } else { 0.0 };
            assert!(
                (value - expected).abs() <= 1e-6,
                "{label}: {name} must not scale with space_fraction {sf}: \
                 reference={reference_value}, expected={expected}, got={value}"
            );
        }

        let expected_core_thermal = if sf > 0.0 {
            reference.core_thermal_w
        } else {
            0.0
        };
        assert!(
            (sample.core_thermal_w - expected_core_thermal).abs() <= 1e-6,
            "{label}: CoreOutput.flows.thermal_output_w must not scale with \
             space_fraction {sf}: reference={}, expected={expected_core_thermal}, got={}",
            reference.core_thermal_w,
            sample.core_thermal_w
        );

        // The intensive channels are only comparable while the unit serves: a
        // zero service fraction resolves the step to Standby, where the
        // compressor-gated channels (runtime, defrost state, speed) are idle
        // and only the setpoints carry over. The Standby contract is asserted
        // in the zero-fraction branch below.
        if sf > 0.0 {
            for ((name, reference_value), (_, value)) in reference
                .intensive_channels
                .iter()
                .zip(&sample.intensive_channels)
            {
                assert_eq!(
                    value.to_bits(),
                    reference_value.to_bits(),
                    "{label}: {name} is intensive and must not change at space_fraction {sf}: \
                     reference={reference_value}, got={value}"
                );
            }
        }

        let expected_borehole = if sf > 0.0 {
            reference.borehole_heat_w
        } else {
            0.0
        };
        assert!(
            (sample.borehole_heat_w - expected_borehole).abs() <= 1e-6,
            "{label}: the served borehole heat extraction must not scale with \
             space_fraction {sf}: reference={}, expected={expected_borehole}, got={}",
            reference.borehole_heat_w,
            sample.borehole_heat_w
        );

        if sf > 0.0 {
            assert_eq!(
                reference.thermal_ports.len(),
                sample.thermal_ports.len(),
                "{label}: the same thermal ports must be written at every fraction"
            );
            for ((zone, reference_sensible, reference_latent), (sample_zone, sensible, latent)) in
                reference.thermal_ports.iter().zip(&sample.thermal_ports)
            {
                assert_eq!(
                    zone, sample_zone,
                    "{label}: the thermal ports must be written to the same zones"
                );
                for (name, reference_value, value) in [
                    ("sensible", reference_sensible, sensible),
                    ("latent", reference_latent, latent),
                ] {
                    assert!(
                        (value - reference_value).abs() <= 1e-6,
                        "{label}: zone {zone:?} thermal {name} must not scale with \
                         space_fraction {sf}: reference={reference_value}, got={value}"
                    );
                }
            }
            let reference_cop = reference
                .cop
                .expect("the full-fraction step registers a COP");
            let cop = sample.cop.expect("a served step registers a COP");
            assert!(
                (cop - reference_cop).abs() <= 1e-9,
                "{label}: COP must stay invariant under space_fraction {sf}: \
                 reference={reference_cop}, got={cop}"
            );
            assert_eq!(
                sample.mode, reference.mode,
                "{label}: a served heating step keeps its operating mode"
            );
        } else {
            for (name, value) in &sample.channels {
                assert!(
                    value.abs() <= 1e-12,
                    "{label}: a zero-fraction step must write nothing to {name}, got {value}"
                );
            }
            for (zone, sensible, latent) in &sample.thermal_ports {
                assert!(
                    sensible.abs() <= 1e-9 && latent.abs() <= 1e-9,
                    "{label}: a zero-fraction step serves no thermal heat, got \
                     zone {zone:?} sensible={sensible} latent={latent}"
                );
            }
            assert_eq!(
                sample.cop, None,
                "{label}: COP must be undefined at space_fraction 0"
            );
            assert_eq!(
                sample.mode,
                Some(OperatingMode::Standby),
                "{label}: a zero-fraction heating call resolves to Standby"
            );
        }
    }

    /// A positive declared fraction delivers the full nameplate on every
    /// extensive surface a heat-pump heater step serves, and intensive channels
    /// stay invariant. The sweep covers all four heating classes plus the
    /// electric and combustion backup compositions, so the ER, fuel, pump,
    /// pan-heater, defrost, latent, duct-loss and GSHP borehole channels are all
    /// exercised. The fraction must not scale the electrical, fuel or submeter
    /// inputs.
    #[test]
    fn heating_served_extensives_ignore_space_fraction() {
        type Fixture = (
            &'static str,
            &'static str,
            fn(f64) -> EquipmentConfig,
            &'static [&'static str],
        );
        let registry = EquipmentRegistry::new();
        let environment = env(18.0, -5.0, 0.005);
        let fixtures: [Fixture; 6] = [
            (
                "ASHP heater",
                "ASHP Heater",
                ashp_heater_at,
                &[
                    "HEATING_LATENT_W",
                    "DEFROST_Q_W",
                    "DEFROST_EXTRA_POWER_W",
                    "DUCT_LOSS_W",
                ],
            ),
            (
                "MSHP heater",
                "MSHP Heater",
                mshp_heater_at,
                &["PAN_HEATER_KW"],
            ),
            (
                "GSHP heater",
                "GSHP Heater",
                gshp_heater_at,
                &["PUMP_POWER_KW"],
            ),
            (
                "WSHP heater",
                "WSHP Heater",
                wshp_heater_at,
                &["PUMP_POWER_KW"],
            ),
            (
                "electric-backup ASHP heater",
                "ASHP Heater",
                ashp_heater_electric_backup_at,
                &["ER_CAPACITY_W", "BACKUP_ER_KW"],
            ),
            (
                "gas-backup ASHP heater",
                "ASHP Heater",
                ashp_heater_gas_backup_at,
                &["FUEL_INPUT_W", "PORT_FUEL_W", "CORE_FUEL_W"],
            ),
        ];
        for (label, class, config_for, must_be_nonzero) in fixtures {
            let reference_cfg = config_for(1.0);
            let mut reference_eq = registry.create(class, reference_cfg.clone()).unwrap();
            reference_eq.init(&reference_cfg, &environment).unwrap();
            let reference = sample_heater_step(reference_eq.as_mut(), &environment, 20_000.0);
            for channel in must_be_nonzero {
                assert!(
                    heater_channel(&reference, channel).abs() > 1e-6,
                    "{label}: the full-fraction reference must exercise {channel} \
                     so its scaling is not vacuous"
                );
            }
            for sf in [0.0, 0.2, 0.4, 0.6] {
                let cfg = config_for(sf);
                let mut eq = registry.create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &environment).unwrap();
                let sample = sample_heater_step(eq.as_mut(), &environment, 20_000.0);
                assert_heating_delivers_full_nameplate(&reference, &sample, sf, label);
            }
        }
    }

    /// A binding power limit is part of the control composition the base
    /// carries: the base is what the same limited state draws at the
    /// reference voltage. The heater applies its limit to the voltage-scaled
    /// draw (the cap clamps the final watts), so at a sag the capped draw is
    /// flat at the limit and the response is the identity; a base built by
    /// un-scaling the capped components through their rows answers the
    /// uncapped blend instead (the limit's ratio divided back out), a
    /// response the engine never takes.
    #[test]
    fn power_limited_moment_reports_the_capped_reference_draw() {
        let cfg = heater_config_with(|typed| {
            // The HP side alone, so the cap composition is the compressor
            // and blower: no on/off backup to shed.
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(300.0);
        });
        let environment = env(18.0, 10.0, 0.005);

        let run = |voltage_pu: f64, limit_w: Option<f64>| -> ASHPHeater {
            let mut env_run = env(18.0, 10.0, 0.005);
            env_run.grid.voltage_pu = voltage_pu;
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            if let Some(max_power_w) = limit_w {
                eq.apply_control(&ControlSignal::PowerLimit {
                    max_power_w,
                    ramp_rate_w_per_s: None,
                })
                .unwrap();
            }
            eq.update_control(&env_run);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env_run, Duration::from_secs(60), &mut ports)
                .unwrap();
            eq
        };
        let draw = |eq: &ASHPHeater| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the heater must report its draw, got {other:?}"),
        };

        let full_w = draw(&run(1.0, None));
        assert!(full_w > 0.0, "fixture: the heater must run");
        let limit_w = 0.5 * full_w;
        let capped_reference_w = draw(&run(1.0, Some(limit_w)));
        assert!(
            (capped_reference_w - limit_w).abs() < 1e-9,
            "fixture: the cap must bind at the reference voltage \
             ({limit_w} W of {full_w} W), got {capped_reference_w}"
        );

        let sag = run(0.5, Some(limit_w));
        let sag_draw = draw(&sag);
        assert!(
            (sag_draw - limit_w).abs() < 1e-9,
            "fixture: the cap clamps the scaled draw, so the limited draw is \
             the same at 0.5 pu ({limit_w} W), got {sag_draw}"
        );

        let base = sag
            .nominal_electric_draw_w()
            .expect("the limited step reports its base");
        assert!(
            (base - capped_reference_w).abs() < 1e-6 * capped_reference_w,
            "the base must be the same limited state's reference draw \
             {capped_reference_w}, got {base} (the uncapped composition's \
             un-scaled blend)"
        );
        let response = sag_draw / base;
        assert!(
            (response - 1.0).abs() < 1e-9,
            "a draw the cap holds flat at the limit has the identity \
             response, got {response}"
        );
    }

    #[test]
    fn typed_heating_setpoint_source_drives_control_state() {
        let cfg = heater_config_with(|typed| {
            let mut weekday = [18.0; 24];
            weekday[1] = 22.0;
            typed.common.setpoint.heating_setpoint_source =
                Some(ScheduleSourceConfig::DailyProfile {
                    weekday,
                    weekend: weekday,
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                });
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());

        let env_hour0 = env_at(20.5, 5.0, 0.003, 0);
        eq.init(&cfg, &env_hour0).unwrap();
        assert_eq!(
            eq.update_control(&env_hour0),
            OperatingMode::Off,
            "hour-0 schedule setpoint 18C must keep the heater off at zone 20.5C"
        );

        let env_hour1 = env_at(20.5, 5.0, 0.003, 3600);
        assert_eq!(
            eq.update_control(&env_hour1),
            OperatingMode::HeatingHP,
            "hour-1 schedule setpoint 22C must call for heating at zone 20.5C"
        );
    }

    #[test]
    fn stage_heating_eirs_override_rated_heating_eir() {
        let cfg = heater_config_with(|typed| {
            typed.common.heating_eir = Some(0.401);
            typed.common.stage_heating_eirs = Some(vec![0.25]);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env(18.0, 0.0, 0.003)).unwrap();
        assert_eq!(
            eq.core.hvac.config.eir_by_stage,
            vec![0.25],
            "per-stage heating EIRs must override rated heating_eir"
        );
    }

    #[test]
    fn two_speed_ashp_uses_typed_time_control_and_escalates_after_dwell() {
        let cfg = heater_config_with(|typed| {
            typed.common.number_of_speeds = 2;
            typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(0.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env0 = env_at(18.0, 5.0, 0.003, 0);
        eq.init(&cfg, &env0).unwrap();
        assert_eq!(
            eq.core.hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedTime
        );

        let mode0 = eq.update_control(&env0);
        assert_eq!(mode0, OperatingMode::HeatingHP);
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, 0,
            "two-speed ASHP must start at low stage under OCHRE time control"
        );
        eq.step(&env0, Duration::from_secs(60), &mut ports).unwrap();

        for minute in 1..=5 {
            ports.zero();
            let env_next = env_at(18.0 - 0.1 * minute as f64, 5.0, 0.003, minute * 60);
            eq.update_control(&env_next);
            eq.step(&env_next, Duration::from_secs(60), &mut ports)
                .unwrap();
        }

        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, 1,
            "after the 300s dwell expires and zone temperature keeps falling, two-speed ASHP must escalate to high stage"
        );
    }

    #[test]
    fn two_speed_ashp_solver_stage_change_resets_dwell_for_starved_fallback() {
        let cfg = heater_config_with(|typed| {
            typed.common.number_of_speeds = 2;
            typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(0.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let initial = env_at(18.0, 5.0, 0.003, 0);
        eq.init(&cfg, &initial).unwrap();

        for minute in 0..=5 {
            let env = env_at(18.0 - 0.1 * minute as f64, 5.0, 0.003, minute * 60);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 20_000.0,
                degraded: false,
            })
            .unwrap();
            assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
            assert_eq!(eq.core.hvac.runtime.last_speed_index, 1);
            eq.step(&env, Duration::from_secs(60), &mut heater_test_ports())
                .unwrap();
        }

        let low_request = env_at(17.4, 5.0, 0.003, 360);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 1_500.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&low_request), OperatingMode::HeatingHP);
        assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
        eq.step(
            &low_request,
            Duration::from_secs(60),
            &mut heater_test_ports(),
        )
        .unwrap();
        assert_eq!(
            eq.core.hvac.runtime.time_at_current_speed_s, 60.0,
            "the solver-driven move to the low stage must restart its dwell"
        );

        let starved = env_at(17.3, 5.0, 0.003, 420);
        assert_eq!(eq.update_control(&starved), OperatingMode::HeatingHP);
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, 0,
            "a starved full-duty call must not inherit the high stage's completed dwell"
        );
    }

    /// The pan heater runs on ambient temperature alone: OCHRE
    /// MinisplitAHSPHeater.calculate_power_and_heat (HVAC.py:1489-1497)
    /// sets `pan_heater_on = pan_heater_kw > 0 and t_ext < pan_heater_temp`
    /// after the base class power computation, so the 0.150 kW condensate-pan
    /// draw (class attribute, HVAC.py:1482) appears on every step below 0 C
    /// including standby, where the compressor never runs. HARES gated the
    /// same draw on compressor operation and read zero energy across every
    /// standby step of the heating season.
    #[test]
    fn mshp_pan_heater_draws_on_winter_standby() {
        let cfg = mshp_config_with(|_| {});
        let mut eq = MinisplitHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // Zone above the 21 C heating setpoint plus the 1 C hysteresis and
        // below the 26 C cooling setpoint: the thermostat holds every mode
        // off. Ambient -5 C is below the 0 C pan-heater threshold.
        let e = env(23.0, -5.0, 0.003);
        eq.init(&cfg, &e).unwrap();
        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
            OperatingMode::Off,
            "zone above the heating setpoint must hold the compressor off"
        );

        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            eq.core.pan_heater_on,
            "the pan heater must run on winter standby: OCHRE gates it on \
             ambient temperature alone (HVAC.py:1495)"
        );
        // OCHRE form (HVAC.py:1497): the 0.150 kW rated pan heater lands on
        // the meter with no thermal output ("no impact on sensible heat",
        // HVAC.py:1493). The port carries watts, and every other component is
        // zero in this mode, so the port total
        // is the pan heater's draw alone: 0.150 * KW_TO_W rounds to exactly
        // 150.0 (the product's representation error, 5.6e-15, is below half
        // an ulp at 150, 1.4e-14), and the zero additions that follow are
        // exact.
        let draw_w = ports.electrical.net_active_w();
        assert_eq!(
            draw_w, 150.0,
            "standby draw must be the rated 150 W pan heater, got {draw_w} W"
        );
    }

    /// ER-only operation leaves the compressor off, and the pan heater's
    /// gate does not consult it (OCHRE HVAC.py:1495 conditions on ambient
    /// temperature and the rated draw only): at -5 C the pan heater draws
    /// alongside the backup elements.
    #[test]
    fn pan_heater_draws_in_er_only_mode() {
        let cfg = mshp_config_with(|typed| {
            typed.common.backup_capacity_w = Some(3_000.0);
            typed.er_lockout_temp_c = Some(10.0);
            // Force HP lockout so only ER runs.
            typed.hp_lockout_temp_c = Some(50.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });

        // OAT cold enough to trigger the pan heater and below HP lockout.
        let e = env(18.0, -5.0, 0.003);
        let mut eq = MinisplitHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();

        let mode = eq.update_control(&e);
        assert_eq!(mode, OperatingMode::HeatingER, "must be ER-only mode");

        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            eq.core.pan_heater_on,
            "the pan heater must draw in ER-only mode: OCHRE's gate reads \
             ambient temperature alone (HVAC.py:1495)"
        );
    }

    /// The de-energized bus removes the pan heater's supply: the reference
    /// zeroes the whole electric draw at zero volts (OCHRE Equipment.py
    /// run_zip:201-202, which runs after the pan heater joins electric_kw),
    /// so a dead bus drops the draw an otherwise-identical cold step
    /// carries, while an islanded (energized) bus keeps it.
    #[test]
    fn mshp_pan_heater_drops_on_a_de_energized_bus() {
        let cfg = mshp_config_with(|_| {});
        let mut eq = MinisplitHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let mut e = env(23.0, -5.0, 0.003);
        e.grid.voltage_pu = 0.0;
        e.grid.island_bus_voltage_pu = None;
        eq.init(&cfg, &e).unwrap();
        let mode = eq.update_control(&e);
        assert_eq!(mode, OperatingMode::Off, "the outage forces every mode off");

        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            !eq.core.pan_heater_on,
            "the pan heater must not draw from a de-energized bus"
        );
        let draw_w = ports.electrical.net_active_w();
        assert_eq!(
            draw_w, 0.0,
            "a de-energized bus must carry no electric draw, got {draw_w} W"
        );
    }

    #[test]
    fn minisplit_pan_heater_draws_when_cold() {
        let mut cfg = heater_config();
        cfg.ochre_class = "MSHP Heater".to_string();

        let mut eq = MinisplitHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(20.0, -5.0, 0.004);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(ports.electrical.net_active_w() > 0.0);
    }

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` (presence rules and the
    /// mode/flow guard). Pre-fix, the restore published
    /// `CoreOutput::default()` — all fields `None` against the declared
    /// capabilities (ELECTRIC/HAS_MODE/THERMAL/HAS_SPEED/HAS_SETPOINT/
    /// HAS_COP/REACTIVE).
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(18.0, -3.0, 0.005);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg);
        restored.init(&heater_config(), &env).unwrap();
        restored.load_state(&state).unwrap();
        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("an ASHP heater checkpoint must restore a contract-valid output");
    }

    /// The same restore contract for a dual-fuel heater: the FUEL capability
    /// is declared, so the restored output must carry the fuel flow (the
    /// burner state is not checkpointed; the restored instant carries the
    /// zero-burn flow and the next step recomputes it).
    #[test]
    fn dual_fuel_restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = heater_config_with(|typed| {
            typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(18.0, -3.0, 0.005);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg);
        restored
            .init(
                &heater_config_with(|typed| {
                    typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
                }),
                &env,
            )
            .unwrap();
        restored.load_state(&state).unwrap();
        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a dual-fuel heater checkpoint must restore a contract-valid output");
    }

    #[test]
    fn state_round_trip_preserves_defrost_state() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(18.0, -3.0, 0.005);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let state = eq.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(
            restored.telemetry().get(tk::DEFROST_ACTIVE),
            eq.telemetry().get(tk::DEFROST_ACTIVE)
        );
    }

    #[test]
    fn mode_override_forces_heating_output() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = env(23.0, 5.0, 0.003);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &env).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHP,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            ports.electrical.net_active_w() > 0.0,
            "ModeOverride(HeatingHP) must force compressor power even when the thermostat would otherwise be off"
        );
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::HeatingHP)
        );
    }

    #[test]
    fn dr_forced_off_resumes_thermostat_control_at_event_end() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let env = env(18.0, 5.0, 0.003);
        eq.init(&cfg, &env).unwrap();

        // Before the event the thermostat calls for heat and delivers.
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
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
            let event_env = env_at(18.0, 5.0, 0.003, second);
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
        let after_env = env_at(18.0, 5.0, 0.003, 240);
        assert_eq!(
            eq.update_control(&after_env),
            OperatingMode::HeatingHP,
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
    fn dr_forced_on_returns_to_thermostat_control_at_event_end() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // Zone above the heating band: the unit's own thermostat keeps it off.
        let env = env(23.0, 5.0, 0.003);
        eq.init(&cfg, &env).unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Off);

        // A DR event forces the heat pump on; the forced mode holds through
        // every step of the event.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHP,
        })
        .unwrap();
        for second in [60, 120] {
            let event_env = env_at(23.0, 5.0, 0.003, second);
            assert_eq!(eq.update_control(&event_env), OperatingMode::HeatingHP);
            ports.zero();
            eq.step(&event_env, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert!(
                ports.electrical.net_active_w() > 0.0,
                "the forced-on override must hold through every event step"
            );
        }

        // The event's end returns the unit to its own control: the
        // thermostat, which keeps it off.
        eq.apply_control(&ControlSignal::mode_release()).unwrap();
        let after_env = env_at(23.0, 5.0, 0.003, 240);
        assert_eq!(
            eq.update_control(&after_env),
            OperatingMode::Off,
            "the release must return the forced-on unit to its thermostat"
        );
        ports.zero();
        eq.step(&after_env, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "no delivery after the release when the thermostat is satisfied"
        );
    }

    #[test]
    fn mode_override_and_cleared_state_survive_checkpoint_round_trip() {
        let cfg = heater_config();
        let env = env(23.0, 5.0, 0.003);

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHP,
        })
        .unwrap();

        let state = eq.save_state().unwrap();
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.core.ctrl_mode_override,
            Some(OperatingMode::HeatingHP),
            "the forced mode must survive the checkpoint round trip"
        );
        assert_eq!(
            restored.update_control(&env),
            OperatingMode::HeatingHP,
            "the restored unit must still honour the forced mode"
        );

        restored
            .apply_control(&ControlSignal::mode_release())
            .unwrap();
        let cleared_state = restored.save_state().unwrap();
        let mut cleared = ASHPHeater::new(cfg.clone());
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
    fn heat_pump_core_output_matches_scaled_electric_ports() {
        let cfg = heater_config_with(|typed| {
            typed.common.fraction_heating_load_served = Some(0.5);
            typed.common.backup_capacity_w = Some(0.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = env(18.0, 5.0, 0.003);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &env).unwrap();

        let mode = eq.update_control(&env);
        assert_eq!(mode, OperatingMode::HeatingHP);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let port_w = ports.electrical.net_active_w();
        let telemetry_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let core_w = match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(v)) => v,
            _ => 0.0,
        };
        assert!(
            ((telemetry_w) - port_w).abs() < 1.0,
            "heat-pump telemetry electric_w must match the scaled electrical port draw"
        );
        assert!(
            ((core_w) - port_w).abs() < 1.0,
            "heat-pump core_output electric_w must match the scaled electrical port draw"
        );
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::HeatingHP)
        );
    }

    // Regression: in ideal mode the ER element fills the continuous thermal
    // residual rather than firing at full rated capacity. A coarse solver step
    // requests a continuous thermal target, so a 2 kW request with er_stages=1
    // and a 4 kW rated element delivers exactly 2 kW. Firing the full 4 kW would
    // overshoot the zone by the difference on every step (the square-wave
    // oscillation this branch replaces).
    #[test]
    fn er_ideal_mode_single_stage_fills_the_thermal_residual() {
        // Lock HP out so only ER runs; this isolates ER draw in electric_w.
        // Use ideal-capacity control to request a 2000 W residual on ER:
        // ideal_capacity_w = 2000 W, fan = 0 W, HP off.
        let mut cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(0.0); // zero fan to isolate ER draw
        });
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
        let backup_capacity_w = 4_000.0_f64;
        let requested_w = 2_000.0_f64;
        // OAT=0°C is below ER lockout (4.44°C) so ER is temperature-permitted
        let env_cold = env(18.0, 0.0, 0.003);

        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &env_cold).unwrap();

        // Trigger thermostat into Heating mode, then request the partial residual.
        let mode = eq.update_control(&env_cold);
        assert_eq!(mode, OperatingMode::HeatingER, "HP must be locked out");
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: requested_w,
            degraded: false,
        })
        .expect("ideal-capacity control accepted");
        eq.step(&env_cold, Duration::from_secs(60), &mut ports)
            .unwrap();

        let er_capacity_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let er_stages_on = eq.telemetry().get(tk::ER_STAGES_ON).unwrap_or(0.0);
        assert!(
            (er_capacity_w - requested_w).abs() < 1e-6,
            "single-stage ER must fill the {requested_w} W residual exactly, \
             got {er_capacity_w:.1} W",
        );
        assert!(
            (er_stages_on - 1.0).abs() < 1e-6,
            "a positive residual under one stage's {backup_capacity_w} W rating \
             must report 1 stage on, got {er_stages_on}",
        );
        assert!(er_capacity_w > 0.0, "ER must produce some thermal output");
    }

    // Multi-stage ER in ideal mode: with er_stages=2, backup_capacity_w=10_000 W,
    // each stage = 5000 W. The element fills the continuous residual exactly, so a
    // 3 kW residual delivers 3 kW; `er_stages_on` reports the minimum stages that
    // cover it, ceil(3000/5000) = 1. A 7 kW residual delivers 7 kW with
    // ceil(7000/5000) = 2 stages on.
    #[test]
    fn er_multi_stage_ideal_mode_fills_residual_and_reports_minimum_stages() {
        let backup_capacity_w = 10_000.0_f64;

        // Scenario 1: residual = 3 kW → continuous fill of 3 kW, 1 stage reported
        let mut cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(backup_capacity_w);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(0.0);
            typed.common.er_stages = 2;
        });
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());

        let env_cold = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &env_cold).unwrap();

        let mode = eq.update_control(&env_cold);
        assert_eq!(mode, OperatingMode::HeatingER, "HP must be locked out");
        // Request 3 kW, filled exactly and reported as 1 stage
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 3_000.0,
            degraded: false,
        })
        .expect("ideal-capacity control accepted");
        eq.step(&env_cold, Duration::from_secs(60), &mut ports)
            .unwrap();

        let er_capacity_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let er_stages_on = eq.telemetry().get(tk::ER_STAGES_ON).unwrap_or(0.0);
        assert!(
            (er_capacity_w - 3_000.0).abs() < 1e-6,
            "2-stage ER with a 3 kW residual must fill it exactly (3000 W), \
             got {er_capacity_w:.1} W",
        );
        assert!(
            (er_stages_on - 1.0).abs() < 1e-6,
            "2-stage ER with 3 kW residual must report 1 stage on, got {er_stages_on}",
        );

        // Scenario 2: residual = 7 kW → continuous fill of 7 kW, 2 stages reported
        let mut eq2 = ASHPHeater::new(cfg.clone());
        let mut ports2 = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq2.init(&cfg, &env_cold).unwrap();
        eq2.update_control(&env_cold);
        eq2.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 7_000.0,
            degraded: false,
        })
        .expect("ideal-capacity control accepted");
        eq2.step(&env_cold, Duration::from_secs(60), &mut ports2)
            .unwrap();

        let er_capacity_w2 = eq2.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let er_stages_on2 = eq2.telemetry().get(tk::ER_STAGES_ON).unwrap_or(0.0);
        assert!(
            (er_capacity_w2 - 7_000.0).abs() < 1e-6,
            "2-stage ER with a 7 kW residual must fill it exactly (7000 W), \
             got {er_capacity_w2:.1} W",
        );
        assert!(
            (er_stages_on2 - 2.0).abs() < 1e-6,
            "2-stage ER with 7 kW residual must report 2 stages on, got {er_stages_on2}",
        );
        assert!(
            er_capacity_w2 <= backup_capacity_w + 1e-6,
            "ER must not exceed the {backup_capacity_w:.0} W rated capacity, \
             got {er_capacity_w2:.1} W",
        );
    }

    /// The ideal-mode ER residual and its minimum-stage report are owned by one
    /// shared `compute_step` branch, so every heat-pump class and both backup
    /// energy carriers must produce the same fan-heat-balanced residual when
    /// backup runs. A `ModeOverride` isolates that branch from each class's own
    /// compressor and thermostat mode selection.
    #[test]
    fn ideal_er_residual_modulation_is_uniform_across_classes_and_fuel() {
        const BACKUP_W: f64 = 6_000.0;
        const FAN_W: f64 = 300.0;
        const REQUEST_W: f64 = 3_000.0;
        let registry = EquipmentRegistry::new();
        let environment = env(18.0, 7.0, 0.002);
        for class in ["ASHP Heater", "MSHP Heater", "GSHP Heater", "WSHP Heater"] {
            for fuel in [None, Some(FuelType::Gas)] {
                let mut cfg = heat_pump_heater_at(class, 1.0, |typed| {
                    typed.common.backup_capacity_w = Some(BACKUP_W);
                    typed.common.backup_eir = Some(1.0);
                    typed.common.backup_fuel = fuel;
                    typed.common.fan_power_w = Some(FAN_W);
                    typed.common.er_stages = 2;
                    // This test isolates cross-class residual modulation, so it
                    // keeps unity DSE: the ducted inversion is covered by the
                    // dedicated ideal-capacity DSE tests.
                    typed.common.duct = crate::DuctConfig {
                        dse_heat: Some(1.0),
                        ..Default::default()
                    };
                });
                cfg.test_extras_mut()
                    .insert("use_ideal_capacity".to_string(), true.into());
                let label = format!("{class} with {fuel:?} backup");

                let mut eq = registry.create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &environment).unwrap();
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::HeatingER,
                })
                .unwrap();
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: REQUEST_W,
                    degraded: false,
                })
                .unwrap();
                assert_eq!(
                    eq.update_control(&environment),
                    OperatingMode::HeatingER,
                    "{label}: the override must force ER-only operation"
                );
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&environment, Duration::from_secs(900), &mut ports)
                    .unwrap();

                let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(f64::NAN);
                let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(f64::NAN);
                let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(f64::NAN);
                assert!(hp_w.abs() < 1e-6, "{label}: the compressor is off");
                // The fan's magnitude is each class's own policy; the invariant is
                // that the element fills the residual after whatever fan heat the
                // step delivers, so the gross output lands on the request.
                assert!(
                    (hp_w + er_w + fan_w - REQUEST_W).abs() < 1e-6,
                    "{label}: hp + er + fan must land on the {REQUEST_W:.0} W request, \
                     got {:.1} W",
                    hp_w + er_w + fan_w
                );
                assert!(
                    (er_w - (REQUEST_W - fan_w)).abs() < 1e-6,
                    "{label}: ER must fill the residual after fan heat ({:.1} W), \
                     got {er_w:.1} W",
                    REQUEST_W - fan_w
                );
                assert!(
                    er_w < BACKUP_W - 1.0,
                    "{label}: ER must modulate below the {BACKUP_W:.0} W rating, got {er_w:.1} W"
                );
                assert_eq!(
                    eq.telemetry().get(tk::ER_STAGES_ON),
                    Some(1.0),
                    "{label}: a residual under one 3000 W stage reports 1 stage on"
                );
                // The carrier differs, the thermal fill does not: a combustion
                // backup reports fuel flow and no electric resistance draw.
                if fuel.is_some() {
                    assert!(
                        eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(0.0) > 0.0,
                        "{label}: a combustion backup must report its fuel flow"
                    );
                    assert_eq!(
                        eq.telemetry().get(tk::BACKUP_ER_KW),
                        Some(0.0),
                        "{label}: a combustion backup draws no electric resistance power"
                    );
                } else {
                    assert!(
                        eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0) > 0.0,
                        "{label}: electric resistance backup must report its draw"
                    );
                }
            }
        }
    }

    /// An ER-only ideal step balances fan heat against the compressor-off
    /// telemetry. When the compressor is locked out, the ideal variable-speed
    /// control still brackets the request against the compressor ladder; the
    /// fan's part-load factor must remain the ER load fraction
    /// (`ideal / backup`) so the fan does not run at the compressor's bracket
    /// duty while the compressor is off. Fan heat is delivered into the zone,
    /// so the ER element fills only the residual after it, and the step reports
    /// a neutral part-load factor with zero compressor runtime and no COP.
    #[test]
    fn er_only_ideal_step_balances_fan_heat_and_reports_compressor_off_telemetry() {
        const BACKUP_W: f64 = 6_000.0;
        const FAN_W: f64 = 300.0;
        const AIRFLOW_M3_S_PER_W: f64 = 4.0e-5;
        const REQUEST_W: f64 = 3_000.0;
        // Two identical stages keep the selected stage's capacity fixed, so
        // the fan's declared power is FAN_W at every selection.
        const STAGE_W: f64 = 10_000.0;
        let cfg = mshp_config_with(|typed| {
            typed.common.heating_capacity_w = None;
            typed.common.stage_heating_capacities_w = Some(vec![STAGE_W, STAGE_W]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(BACKUP_W);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(FAN_W);
            typed.common.airflow_m3_s_per_w = Some(AIRFLOW_M3_S_PER_W);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.hp_lockout_temp_c = Some(10.0); // compressor locked out at 0 C
            typed.er_lockout_temp_c = Some(100.0);
        });
        let mut eq = MinisplitHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let cold = env(18.0, 0.0, 0.003);
        eq.init(&cfg, &cold).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .expect("ideal-capacity control accepted");
        assert_eq!(
            eq.update_control(&cold),
            OperatingMode::HeatingER,
            "the compressor must be locked out at 0 C"
        );
        eq.step(&cold, Duration::from_secs(60), &mut ports).unwrap();

        // The load fraction is REQUEST / BACKUP; the fan's declared power is
        // the stage's FAN_W. The compressor bracket duty would instead scale
        // the fan by REQUEST / STAGE.
        let load_fraction = REQUEST_W / BACKUP_W;
        assert!(
            (eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(-1.0) - load_fraction).abs() < 1e-12,
            "the ER-only part-load ratio must be the delivered load fraction {load_fraction}, \
             got {:?}",
            eq.telemetry().get(tk::PART_LOAD_RATIO),
        );
        let expected_fan_w = FAN_W * load_fraction;
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        assert!(
            (fan_w - expected_fan_w).abs() < 1e-6,
            "the ER-only fan must follow the delivered load ({expected_fan_w:.1} W), \
             got {fan_w:.3} W (the compressor bracket duty would give {} W)",
            FAN_W * (REQUEST_W / STAGE_W),
        );

        // Fan heat lands in the zone, so the element fills only the residual
        // after it: gross = hp + er + fan = REQUEST, with er = REQUEST - fan.
        let expected_er_w = REQUEST_W - expected_fan_w;
        let er_capacity_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (er_capacity_w - expected_er_w).abs() < 1e-6,
            "the ER-only element must fill the {expected_er_w:.1} W residual after fan heat, \
             got {er_capacity_w:.1} W",
        );
        assert_eq!(
            eq.telemetry().get(tk::ER_STAGES_ON),
            Some(1.0),
            "a positive residual below the single stage's rating must report 1 stage on",
        );
        let gross_w = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);
        assert!(
            (gross_w - REQUEST_W).abs() < 1e-6,
            "hp + er + fan must land on the {REQUEST_W:.0} W ideal request, got {gross_w:.1} W",
        );

        // The compressor never ran: its cycling degradation is neutral, its
        // runtime fraction is zero, and there is no COP to report.
        assert_eq!(
            eq.telemetry().get(tk::PART_LOAD_FACTOR),
            Some(1.0),
            "a compressor-off step must report a neutral part-load factor",
        );
        assert_eq!(
            eq.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "a compressor-off step must report zero compressor runtime",
        );
        assert!(
            eq.core_output().performance.cop.is_none(),
            "a compressor-off step has no COP to report",
        );
    }

    // er_stages validation: values outside [1, 4] must produce loud errors.
    #[test]
    fn er_stages_validation_rejects_zero() {
        let cfg = HeatPumpHeaterConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                er_stages: 0,
                ..HeatPumpCommonConfig::default()
            },
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string().contains("er_stages must be in [1, 4]"),
            "validation must reject er_stages=0; got: {err}",
        );
    }

    #[test]
    fn er_stages_validation_rejects_five() {
        let cfg = HeatPumpHeaterConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                er_stages: 5,
                ..HeatPumpCommonConfig::default()
            },
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string().contains("er_stages must be in [1, 4]"),
            "validation must reject er_stages=5; got: {err}",
        );
    }

    #[test]
    fn er_stages_defaults_to_one() {
        let json = serde_json::json!({
            "heating_capacity_w": 10_000.0,
            "heating_eir": 0.25,
        });
        let cfg: HeatPumpHeaterConfig = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.common.er_stages, 1, "default er_stages must be 1",);
    }

    // Regression: ER-only mode must still include blower fan power.
    // If HP is locked out and ER is active, electric_w must be strictly greater
    // than strip-power alone when fan power is configured.
    #[test]
    fn er_only_mode_includes_fan_power_in_electric_w() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(500.0);
        });

        // OAT below HP lockout and below ER lockout -> HP unavailable, ER allowed.
        let env = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &env).unwrap();
        let mode = eq.update_control(&env);
        assert_eq!(
            mode,
            OperatingMode::HeatingER,
            "setup must force ER-only mode"
        );
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(
            electric_w > 4.0,
            "ER-only electric power must include fan draw (expected >4.0 kW), got {electric_w:.6} kW"
        );
    }

    // Regression guard: ER-only mode must not leak compressor contribution.
    // When HP is locked out and control selects HeatingER, compressor telemetry
    // must be exactly zero for the step.
    #[test]
    fn er_only_mode_has_zero_compressor_power() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(500.0);
        });

        // OAT below HP lockout and below ER lockout -> HP unavailable, ER allowed.
        let env = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &env).unwrap();
        let mode = eq.update_control(&env);
        assert_eq!(mode, OperatingMode::HeatingER);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(f64::NAN);
        assert!(
            compressor_w.abs() <= 1e-12,
            "ER-only mode must report zero compressor power, got {compressor_w:.9} kW"
        );
    }

    // Regression: step() used to call update_control() internally, causing the
    // thermostat FSM to execute twice per timestep. Verify that calling step()
    // without a prior update_control() does NOT change operating mode.
    #[test]
    fn step_does_not_call_update_control_internally() {
        // After init the heater is Off. Zone is cold (18°C vs setpoint 21°C),
        // so an internal update_control() inside step() would switch to heating.
        // If step() is pure physics (no control), the mode stays Off.
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let environment = env(18.0, 5.0, 0.005);
        eq.init(&cfg, &environment).unwrap();
        // Deliberately skip update_control() before step()
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        // operating_mode telemetry code 0.0 = OperatingMode::Off.as_code()
        assert_eq!(
            eq.telemetry().get(tk::OPERATING_MODE),
            Some(0.0),
            "step() must not change operating mode; it must remain Off when \
             update_control() was never called",
        );
    }

    #[test]
    fn default_lockout_below_hp_threshold_runs_er_only() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        // OAT below default HP lockout (-17.78C) and below ER lockout (4.44C):
        // HP must be disabled while ER is allowed.
        let cold_env = env(18.0, -20.0, 0.003);
        eq.init(&cfg, &cold_env).unwrap();

        let mode = eq.update_control(&cold_env);
        assert_eq!(
            mode,
            OperatingMode::HeatingER,
            "with default lockouts and OAT=-20C, HP should be locked out and ER should heat"
        );
    }

    #[test]
    fn partial_bus_availability_closes_the_electrical_split() {
        let cfg = heater_config_with(|typed| {
            typed.common.fraction_heating_load_served = Some(0.5);
            typed.common.duct.dse_heat = Some(0.8);
        });
        let run = |state: &EnvironmentState| {
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            eq.update_control(state);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(state, Duration::from_secs(60), &mut ports).unwrap();
            (eq, ports)
        };

        let full = run(&env(18.0, 5.0, 0.003));
        let mut transfer_env = env(18.0, 5.0, 0.003);
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        let full_load = full.1.electrical.load_power_w;
        let partial_load = partial.1.electrical.load_power_w;
        assert!(full_load > 0.0);
        assert!((partial_load - full_load * 0.5).abs() < 1e-9 * full_load);
        assert!(
            (partial.1.electrical.switchover_unserved_w - (full_load - partial_load)).abs()
                < 1e-9 * full_load,
            "served and unserved power must use the same availability fraction"
        );
        for key in [tk::HP_CAPACITY_W, tk::DUCT_LOSS_W] {
            let full_value = full.0.telemetry().get(key).unwrap();
            let partial_value = partial.0.telemetry().get(key).unwrap();
            assert!(full_value > 0.0, "fixture: {key} must be active");
            assert!(
                (partial_value - full_value * 0.5).abs() < 1e-9 * full_value,
                "{key} must follow the energized fraction: full {full_value}, partial {partial_value}"
            );
        }
    }

    #[test]
    fn partial_bus_availability_composes_across_thermal_and_electrical() {
        let sf = 0.4;
        let avail = 0.5;
        // The declared fraction no longer scales the served surface, so the
        // partial-availability factor is the availability alone.
        let combined = avail;
        let run = |fraction: f64, energized_fraction: f64| {
            let cfg = heater_config_with(|typed| {
                typed.common.fraction_heating_load_served = Some(fraction);
                typed.common.duct.dse_heat = Some(0.8);
            });
            let mut state = env(18.0, 5.0, 0.003);
            if energized_fraction < 1.0 {
                state.grid.voltage_pu = 0.0;
                state.grid.island_bus_voltage_pu = Some(1.0);
                state.grid.main_energized_fraction = energized_fraction;
            }
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &state).unwrap();
            eq.update_control(&state);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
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
            tk::THERMAL_OUTPUT_W,
            tk::HP_CAPACITY_W,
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
                (both_v - base_v * combined).abs() < 1e-9 * base_v,
                "{key} must scale by availability ({combined}): base {base_v}, both {both_v}"
            );
        }
        assert!(
            (both_ports.thermal[0].sensible_gain_w
                - base_ports.thermal[0].sensible_gain_w * combined)
                .abs()
                < 1e-9 * base_ports.thermal[0].sensible_gain_w.abs(),
            "sensible thermal port must scale by availability"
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

    #[test]
    fn default_lockout_above_er_threshold_runs_hp_only() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        // OAT above default ER lockout (4.44C): ER must be disabled.
        // OAT also above default HP lockout (-17.78C): HP remains available.
        let mild_env = env(18.0, 5.0, 0.003);
        eq.init(&cfg, &mild_env).unwrap();

        let mode = eq.update_control(&mild_env);
        assert_eq!(
            mode,
            OperatingMode::HeatingHP,
            "with default lockouts and OAT=5C, ER should be locked out and HP should heat"
        );
    }

    // Regression: ASHPHeater always used AshpHeatPumpAux regardless of backup
    // capacity, giving a fixed 40.6°C supply temp even with no ER strip heat.
    // With backup_capacity_w=0 the type must be AshpHeatPumpOnly, whose supply
    // temp follows outdoor temperature: 32.2 + 0.15*(OAT - 8.3).
    #[test]
    fn ashp_without_backup_uses_oat_dependent_supply_temp() {
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(0.0);
        });

        // Use OATs above the ER lockout threshold (default 4.44°C) so that
        // er_on=false. With only HP running, update_supply_air_temp() is called
        // and it updates supply_air_temp_c based on OAT for AshpHeatPumpOnly.
        // The field is internal; the test module as a child of heater.rs can
        // access private struct fields of its parent module.
        let oat_a = 5.0_f64; // above ER lockout → ER disabled; supply = 31.705°C
        let oat_b = 15.0_f64; // above ER lockout → ER disabled; supply = 33.205°C

        let env_a = env(18.0, oat_a, 0.005);
        let mut eq_a = ASHPHeater::new(cfg.clone());
        let mut ports_a = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_a.init(&cfg, &env_a).unwrap();
        eq_a.update_control(&env_a);
        eq_a.step(&env_a, Duration::from_secs(60), &mut ports_a)
            .unwrap();
        let supply_a = eq_a.core.hvac.config.supply_air_temp_c;

        let env_b = env(18.0, oat_b, 0.005);
        let mut eq_b = ASHPHeater::new(cfg.clone());
        let mut ports_b = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_b.init(&cfg, &env_b).unwrap();
        eq_b.update_control(&env_b);
        eq_b.step(&env_b, Duration::from_secs(60), &mut ports_b)
            .unwrap();
        let supply_b = eq_b.core.hvac.config.supply_air_temp_c;

        // AshpHeatPumpOnly formula: 32.2 + 0.15*(OAT - 8.3)
        let expected_a = 32.2 + 0.15 * (oat_a - 8.3);
        let expected_b = 32.2 + 0.15 * (oat_b - 8.3);

        assert!(
            (supply_a - expected_a).abs() < 0.01,
            "expected OAT-dependent supply temp {expected_a:.3}°C at OAT {oat_a}°C, \
             got {supply_a:.3}°C",
        );
        assert!(
            (supply_b - expected_b).abs() < 0.01,
            "expected OAT-dependent supply temp {expected_b:.3}°C at OAT {oat_b}°C, \
             got {supply_b:.3}°C",
        );
        assert!(
            (supply_b - supply_a).abs() > 0.1,
            "supply temp must differ between OATs when AshpHeatPumpOnly is selected",
        );
    }

    fn make_env(zone_temp_c: f64, outdoor_c: f64, second: i64) -> EnvironmentState {
        use chrono::{FixedOffset, TimeZone};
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
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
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
                .expect("valid")
                + chrono::Duration::seconds(second),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    #[test]
    fn er_hard_lockout_blocks_er_for_configured_duration() {
        // OCHRE HVAC.py: ER hard lockout prevents strip heat on setpoint increase.
        // With lockout = 600 s and dt = 60 s, ER must be blocked for 10 steps.
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(600.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let initial_env = make_env(16.0, 0.0, 0);
        eq.init(&cfg, &initial_env).unwrap();

        // Step 1: set a higher setpoint to trigger lockout.
        let raised_setpoint = 21.0_f64;
        eq.core
            .hvac
            .apply_control_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(raised_setpoint),
                cooling_setpoint_c: Some(26.0),
                deadband_c: None,
            })
            .ok();

        for step in 0..10 {
            let t = make_env(16.0, 0.0, step * 60);
            let mode = eq.update_control(&t);
            assert!(
                !matches!(
                    mode,
                    OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
                ),
                "ER must be blocked at step {step} during hard lockout, got {mode:?}"
            );
        }

        // After 600 s the lockout expires; zone temp must decline for soft lockout
        // to release (zone_rising uses >= per OCHRE HVAC.py:1338).
        let t_after = make_env(15.0, 0.0, 600);
        let mode_after = eq.update_control(&t_after);
        assert!(
            matches!(
                mode_after,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be allowed after lockout expires, got {mode_after:?}"
        );
    }

    #[test]
    fn er_soft_lockout_blocks_er_while_zone_temp_is_rising() {
        // OCHRE HVAC.py: two-stage lockout -- after hard lockout expires, ER stays
        // off while zone temp is still rising (heat pump is winning the load).
        // The soft stage needs an explicit time beyond the hard one (the
        // soft time defaults to the hard lockout's own value, where the
        // stage is inert and the ER engages at the hard expiry).
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(60.0);
            typed.er_soft_lockout_time_s = Some(120.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(16.0, 0.0, 0)).unwrap();

        // Raise setpoint to 21°C to trigger hard lockout (+3°C above 18°C).
        eq.core
            .hvac
            .apply_control_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: None,
            })
            .ok();

        // Step within hard lockout period.
        eq.update_control(&make_env(16.0, 0.0, 0));

        // Step after hard lockout expires but with rising zone temp.
        let mode_rising = eq.update_control(&make_env(17.0, 0.0, 60));
        assert!(
            !matches!(
                mode_rising,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must stay off under soft lockout while zone temp is rising, got {mode_rising:?}"
        );

        // Once zone temp declines, soft lockout clears (>= requires actual decline,
        // not just plateau).
        let mode_stable = eq.update_control(&make_env(16.5, 0.0, 120));
        assert!(
            matches!(
                mode_stable,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be allowed once zone temp declines, got {mode_stable:?}"
        );
    }

    // OCHRE HVAC.py:1338 uses non-strict >= for zone_rising so that a plateaued
    // zone temperature (not yet declining) keeps ER locked out. With strict >
    // the soft lockout would release one timestep early. The soft stage is
    // configured explicitly here (an explicit soft time beyond the hard one;
    // the default soft = hard makes the stage inert).
    #[test]
    fn er_soft_lockout_blocks_er_while_zone_temp_is_plateaued() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(60.0);
            typed.er_soft_lockout_time_s = Some(120.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(16.0, 0.0, 0)).unwrap();

        // Raise setpoint to 21°C to trigger hard lockout.
        eq.core
            .hvac
            .apply_control_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: None,
            })
            .ok();

        // Step within hard lockout period (t=0, zone=16°C).
        eq.update_control(&make_env(16.0, 0.0, 0));

        // Step after hard lockout expires but with zone temp equal to previous
        // (true plateau at 16°C). With >= this must keep ER locked out
        // (16.0 >= 16.0 = true); with > (the old behaviour) ER would be released
        // (16.0 > 16.0 = false).
        let mode_plateau = eq.update_control(&make_env(16.0, 0.0, 60));
        assert!(
            !matches!(
                mode_plateau,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must stay off under soft lockout while zone temp is plateaued (zone_rising >=), \
             got {mode_plateau:?}"
        );

        // Once zone temp actually declines, soft lockout clears.
        let mode_declining = eq.update_control(&make_env(15.5, 0.0, 120));
        assert!(
            matches!(
                mode_declining,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be allowed once zone temp declines, got {mode_declining:?}"
        );
    }

    // Regression counterpart: when backup ER is present the type is
    // AshpHeatPumpAux, which has a fixed 40.6°C supply temp independent of OAT.
    #[test]
    fn ashp_with_backup_uses_fixed_supply_temp() {
        // Use a very cold OAT so that HP runs and update_supply_air_temp is
        // called, then check that the result is the fixed AshpHeatPumpAux value.
        let cfg = heater_config(); // backup_capacity_w = 4_000 W
        let environment = env(18.0, -5.0, 0.005);

        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let supply = eq.core.hvac.config.supply_air_temp_c;
        assert!(
            (supply - 40.6).abs() < 0.01,
            "AshpHeatPumpAux must have fixed 40.6°C supply temp, got {supply:.3}°C",
        );
    }

    // EnergyPlus supplemental-ER upper OAT cap: ER must not fire when OAT is above
    // max_oat_supplemental_c (default 21°C / 69.8°F) even when er_lockout_temp_c
    // is configured high enough that the OCHRE threshold alone would permit ER.
    #[test]
    fn er_blocked_above_max_oat_supplemental() {
        let cfg = heater_config_with(|typed| {
            typed.er_lockout_temp_c = Some(50.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.max_oat_supplemental_c = Some(21.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        // Zone well below setpoint (18°C vs 21°C) so a heating call is active.
        let env_above = env(18.0, 22.0, 0.005); // OAT 22°C > 21°C cap
        eq.init(&cfg, &env_above).unwrap();

        let mode = eq.update_control(&env_above);
        assert!(
            !matches!(
                mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be blocked when OAT ({:.1}°C) exceeds max_oat_supplemental_c (21°C), \
             got {mode:?}",
            env_above.weather.outdoor_temp_c,
        );
    }

    // ER must be allowed when OAT is at or below the max_oat_supplemental_c cap.
    #[test]
    fn er_allowed_below_max_oat_supplemental() {
        let cfg = heater_config_with(|typed| {
            typed.er_lockout_temp_c = Some(50.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.max_oat_supplemental_c = Some(21.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let env_below = env(18.0, 20.0, 0.005); // OAT 20°C <= 21°C cap
        eq.init(&cfg, &env_below).unwrap();

        let mode = eq.update_control(&env_below);
        assert!(
            matches!(
                mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be allowed when OAT ({:.1}°C) is at or below max_oat_supplemental_c (21°C), \
             got {mode:?}",
            env_below.weather.outdoor_temp_c,
        );
    }

    // OCHRE parity: HP lockout does not force ER immediately.
    // ER must still wait for its own thermostat threshold
    // (setpoint - er_setpoint_offset_c).
    #[test]
    fn hp_lockout_does_not_force_er_above_er_threshold() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0); // disable HP at OAT=0°C
            typed.er_lockout_temp_c = Some(5.0); // allow ER at OAT=0°C
            // Default er_setpoint_offset tracks OCHRE formula:
            // deadband * (1.8 - deadband_offset) = 1.0 * (1.8 - 0.2) = 1.6°C.
            typed.er_setpoint_offset_c = None;
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        // Base setpoint=21°C (from helper config), so:
        // HP turn-on threshold ~20.2°C, ER turn-on threshold ~19.4°C.
        // Zone=19.8°C is between them: thermostat requests heating, but ER call is false.
        let env_midband = env(19.8, 0.0, 0.005);
        eq.init(&cfg, &env_midband).unwrap();

        let mode = eq.update_control(&env_midband);
        assert_eq!(
            mode,
            OperatingMode::Off,
            "HP lockout must not force ER above ER threshold; expected Off, got {mode:?}"
        );
    }

    // Regression: ER thermostat uses explicit turn-on/turn-off hysteresis.
    // Once ER turns on at (setpoint - er_offset), it must stay on until the
    // zone reaches setpoint to avoid one-step short-cycling.
    #[test]
    fn er_hysteresis_holds_until_setpoint() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0); // HP unavailable at OAT=0°C.
            typed.er_lockout_temp_c = Some(5.0); // ER allowed at OAT=0°C.
            typed.er_setpoint_offset_c = Some(1.6);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env_at(19.0, 0.0, 0.005, 0)).unwrap();

        // t=0: below turn-on (21.0 - 1.6 = 19.4) -> ER engages.
        let mode_on = eq.update_control(&env_at(19.0, 0.0, 0.005, 0));
        assert_eq!(mode_on, OperatingMode::HeatingER);

        // t=60: above turn-on but still below setpoint -> ER must stay on.
        let mode_hold = eq.update_control(&env_at(19.6, 0.0, 0.005, 60));
        assert_eq!(
            mode_hold,
            OperatingMode::HeatingER,
            "ER must remain on in hysteresis band between turn_on and setpoint"
        );

        // t=120: above setpoint -> ER releases.
        let mode_off = eq.update_control(&env_at(21.1, 0.0, 0.005, 120));
        assert_eq!(
            mode_off,
            OperatingMode::Off,
            "ER must turn off once zone exceeds setpoint"
        );
    }

    // User-configured values above 21°C must be silently clamped to 21°C.
    #[test]
    fn max_oat_supplemental_clamped_to_hard_limit() {
        let cfg = heater_config_with(|typed| {
            typed.er_lockout_temp_c = Some(50.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.max_oat_supplemental_c = Some(30.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let env_above = env(18.0, 22.0, 0.005); // OAT 22°C > clamped cap of 21°C
        eq.init(&cfg, &env_above).unwrap();

        // After clamping, effective cap is 21°C, so OAT=22°C must block ER.
        let mode = eq.update_control(&env_above);
        assert!(
            !matches!(
                mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "OAT (22°C) must block ER after clamping max_oat_supplemental_c from 30→21°C, \
             got {mode:?}",
        );
    }

    // --- DR and control signal tests ---

    // DR Moderate: heating setpoint offset = -1°C.
    // The `update_mode` FSM uses the base setpoints for mode transitions, while
    // `resolve_control` uses the DR-adjusted setpoint for load_ratio calculation.
    // Effect: DR reduces the load_ratio, which reduces heating output (lower PLR).
    // At zone=19°C vs base setpoint=21°C, hysteresis=1: load without DR = (21-19)/1 = 2 (full).
    // With DR Moderate (offset=-1): effective_setpoint=20, load = (20-19)/1 = 1 (still full but lower).
    // To observe a partial-load reduction, use zone inside the hysteresis band (19.5°C):
    // no-DR: load=(21-19.5)/1=1.5 → clamped to 1.0 (full); DR: load=(20-19.5)/1=0.5 (part load).
    // The test verifies that DR Moderate reduces the heating output vs the no-DR case.
    #[test]
    fn dr_moderate_shifts_heating_setpoint_down() {
        let cfg = heater_config(); // heating_setpoint_c=21°C, hysteresis=1°C
        // zone=19.5°C: below base threshold (21-1=20) → baseline enters Heating.
        // DR Moderate: effective_setpoint=20; load_ratio=(20-19.5)/1=0.5 (part load vs full).
        // Use OAT=5°C (above default er_lockout_temp=4.44°C) so ER is temp-blocked.
        let e = env(19.5, 5.0, 0.005);

        // Baseline without DR: full HP output at PLR=1.
        let mut eq_base = ASHPHeater::new(cfg.clone());
        eq_base.init(&cfg, &e).unwrap();
        eq_base.update_control(&e);
        let mut ports_base = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_base
            .step(&e, Duration::from_secs(60), &mut ports_base)
            .unwrap();
        let kw_base = eq_base.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        // With DR Moderate: effective_setpoint=20°C → load_ratio=(20-19.5)/1=0.5 → partial output.
        let mut eq_dr = ASHPHeater::new(cfg.clone());
        eq_dr.init(&cfg, &e).unwrap();
        eq_dr
            .apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::Moderate,
                duration_s: None,
            })
            .unwrap();
        eq_dr.update_control(&e);
        let mut ports_dr = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_dr
            .step(&e, Duration::from_secs(60), &mut ports_dr)
            .unwrap();
        let kw_dr = eq_dr.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        assert!(kw_base > 0.0, "baseline must draw power; got {kw_base}");
        assert!(kw_dr >= 0.0, "DR case must draw non-negative power");
        // DR Moderate reduces the effective setpoint, which lowers load_ratio and thus
        // part-load ratio, resulting in less or equal heating output.
        assert!(
            kw_dr <= kw_base,
            "DR Moderate must not increase heating output; dr={kw_dr:.4}, base={kw_base:.4}"
        );
    }

    #[test]
    fn dr_grid_emergency_resets_dr_duty_cycle() {
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: None,
        })
        .unwrap();

        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();

        assert!(
            (eq.core.dr_duty_cycle - 1.0).abs() < f64::EPSILON,
            "GridEmergency must reset dr_duty_cycle to 1.0; got {}",
            eq.core.dr_duty_cycle
        );
        assert_eq!(
            eq.core.dr_load_fraction, 0.0,
            "GridEmergency must set dr_load_fraction to 0.0; got {}",
            eq.core.dr_load_fraction
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let kw = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert_eq!(kw, 0.0, "GridEmergency must force zero output; got {kw}");
    }

    // GridEmergency: dr_load_fraction=0 → full shed → zero output.
    #[test]
    fn dr_grid_emergency_forces_heater_off() {
        let cfg = heater_config();
        // Zone well below setpoint so heating is clearly needed.
        let e = env(18.0, 5.0, 0.005);

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let kw = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert_eq!(kw, 0.0, "GridEmergency must force zero output; got {kw}");
    }

    // DR with duration_s: the duration names the steps it covers, and the
    // timer advances once per step, at the step's end (the thermal
    // pipeline used to run update_control twice per step, so a countdown
    // there burned two timesteps per step). The release lands on the next
    // step's control pass.
    #[test]
    fn dr_duration_auto_reverts() {
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.005);

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // High DR for 120 s: the two 60-s steps it names both run at the
        // event's 0.8 load fraction.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(120.0),
        })
        .unwrap();

        let step_kw = |eq: &mut ASHPHeater| {
            eq.update_control(&e);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
            eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0)
        };
        let kw_dr = step_kw(&mut eq);
        assert_eq!(
            eq.core.dr_duration_remaining_s,
            Some(60.0),
            "dr_duration_remaining_s must be 60 s after the first of the two \
             named steps; got {:?}",
            eq.core.dr_duration_remaining_s,
        );
        let kw_second = step_kw(&mut eq);
        assert_eq!(
            kw_second, kw_dr,
            "the event's second named step keeps its dispatch level"
        );

        // Auto-revert must clear the duration and restore Normal; the next
        // step runs at full output.
        assert!(
            eq.core.dr_duration_remaining_s.is_none(),
            "dr_duration_remaining_s must be None after auto-revert; got {:?}",
            eq.core.dr_duration_remaining_s,
        );
        assert_eq!(
            eq.core.dr_level,
            DRLevel::Normal,
            "dr_level must revert to Normal after duration expires; got {:?}",
            eq.core.dr_level,
        );
        assert_eq!(
            eq.core.dr_load_fraction, 1.0,
            "the release clears the event's load fraction"
        );
        let kw_after = step_kw(&mut eq);
        assert!(
            kw_after > kw_dr,
            "Output must recover after DR duration expires; \
             dr={kw_dr:.4}, after={kw_after:.4}",
        );
    }

    /// Runs one step and returns its electric draw in kW.
    fn step_electric_kw(eq: &mut ASHPHeater, e: &EnvironmentState) -> f64 {
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(e, Duration::from_secs(60), &mut ports).unwrap();
        eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0)
    }

    /// Runs one full control cycle (prepare, commit, step) and returns the
    /// step's electric draw in kW.
    fn prepare_commit_step_kw(eq: &mut ASHPHeater, e: &EnvironmentState) -> f64 {
        eq.prepare_control(e);
        eq.update_control(e);
        step_electric_kw(eq, e)
    }

    /// The cursor of a shared schedule source, which advances on every read.
    fn shared_source_cursor(source: &Option<ScheduleSource>) -> usize {
        match source {
            Some(ScheduleSource::Shared { cursor, .. }) => *cursor,
            other => panic!("expected a shared schedule source, got {other:?}"),
        }
    }

    // LoadFraction is transient: it scales the step it is applied to, whichever
    // side of the preparation/commit split it arrives on, and resets at the
    // step's tail. A signal dispatched by a Step 2 actor between Step 1c
    // preparation and the committing pass must survive into the step, and the
    // next step runs at full load without re-applying.
    #[test]
    fn load_fraction_survives_preparation_and_resets_after_step() {
        let cfg = heater_config();
        // OAT 5 C keeps ER out (above its 4.44 C lockout), so the draw is HP only.
        let e = env(18.0, 5.0, 0.005);

        let cases = [
            ("zero before prepare_control", 0.0_f64, true),
            (
                "zero between prepare_control and update_control",
                0.0,
                false,
            ),
            ("half before prepare_control", 0.5, true),
            (
                "half between prepare_control and update_control",
                0.5,
                false,
            ),
        ];

        for (label, fraction, before_prepare) in cases {
            // Two instances driven in lockstep: the controlled one takes the
            // transient signal, the reference none. Their committed state
            // stays identical apart from the signal, so the delivered draw
            // ratio is the signal.
            let mut controlled = ASHPHeater::new(cfg.clone());
            let mut reference = ASHPHeater::new(cfg.clone());
            controlled.init(&cfg, &e).unwrap();
            reference.init(&cfg, &e).unwrap();

            let controlled_full = prepare_commit_step_kw(&mut controlled, &e);
            let reference_full = prepare_commit_step_kw(&mut reference, &e);
            assert!(
                controlled_full > 0.0,
                "{label}: the reference step must draw power"
            );
            assert_eq!(
                controlled_full, reference_full,
                "{label}: the lockstep baseline must match"
            );

            if before_prepare {
                controlled
                    .apply_control(&ControlSignal::LoadFraction { fraction })
                    .unwrap();
                controlled.prepare_control(&e);
            } else {
                controlled.prepare_control(&e);
                controlled
                    .apply_control(&ControlSignal::LoadFraction { fraction })
                    .unwrap();
            }
            reference.prepare_control(&e);
            controlled.update_control(&e);
            reference.update_control(&e);
            let controlled_scaled = step_electric_kw(&mut controlled, &e);
            let reference_scaled = step_electric_kw(&mut reference, &e);
            assert!(
                (controlled_scaled - fraction * reference_scaled).abs()
                    <= 1e-9_f64.max(reference_scaled * 1e-9),
                "{label}: LoadFraction {fraction} must scale the step; \
                 controlled={controlled_scaled}, reference={reference_scaled}"
            );

            let controlled_reset = prepare_commit_step_kw(&mut controlled, &e);
            let reference_reset = prepare_commit_step_kw(&mut reference, &e);
            assert!(
                (controlled_reset - reference_reset).abs() <= 1e-9_f64.max(reference_reset * 1e-9),
                "{label}: the next step must run at full load without re-applying; \
                 controlled={controlled_reset}, reference={reference_reset}"
            );
        }
    }

    #[test]
    fn checkpoint_restore_drops_unconsumed_transient_dispatch() {
        let cfg = heater_config();
        let mut e = env(18.0, 5.0, 0.005);
        e.time_res = ChronoDuration::seconds(900);
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &e).unwrap();
        let checkpoint = restored.save_state().unwrap();

        // A restore can replace a half-stepped unit after dispatch applied its
        // transient signal but before a failed step reached the reset tail.
        restored
            .apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        restored
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 500.0,
                degraded: false,
            })
            .unwrap();
        restored.load_state(&checkpoint).unwrap();

        let mut reference = ASHPHeater::new(cfg.clone());
        reference.init(&cfg, &e).unwrap();
        reference.load_state(&checkpoint).unwrap();
        let restored_kw = prepare_commit_step_kw(&mut restored, &e);
        let reference_kw = prepare_commit_step_kw(&mut reference, &e);

        assert!(reference_kw > 0.0);
        assert_eq!(
            restored_kw, reference_kw,
            "restoring a checkpoint must not retain the replaced run's transient dispatch"
        );
    }

    #[test]
    fn checkpoint_restore_drops_an_unconsumed_control_error() {
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.005);
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &e).unwrap();
        let checkpoint = restored.save_state().unwrap();

        restored.core.hvac.thermostat_fsm.cooling_setpoint_source =
            Some(ScheduleSource::TimeWindows {
                windows: vec![hares_types::TimeWindow::new(
                    hares_types::DayFilter::Any,
                    0,
                    1,
                    25.0,
                )],
                default: None,
                rng_state: None,
            });
        let mut failing_env = e.clone();
        failing_env.current_time += ChronoDuration::minutes(1);
        restored.prepare_control(&failing_env);
        assert!(restored.core.hvac.has_control_error());

        // The checkpoint's instant has a matching schedule window. The
        // restored run must not inherit the replaced run's parked error.
        restored.load_state(&checkpoint).unwrap();
        restored.prepare_control(&e);
        assert_eq!(restored.update_control(&e), OperatingMode::HeatingHP);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        restored
            .step(&e, Duration::from_secs(60), &mut ports)
            .expect("the restored run must reach its first step without a stale control error");
    }

    #[test]
    fn transient_dispatch_does_not_leak_past_a_failed_step() {
        let cfg = heater_config();
        let mut initial = make_env(18.0, 5.0, 0);
        initial.time_res = ChronoDuration::seconds(900);
        let mut controlled = ASHPHeater::new(cfg.clone());
        let mut reference = ASHPHeater::new(cfg.clone());
        controlled.init(&cfg, &initial).unwrap();
        reference.init(&cfg, &initial).unwrap();

        // A real schedule can be absent for one instant and present at the
        // next. The failed step consumes its control error and the run can
        // then continue under the tolerated-failure contract.
        let recovering_schedule = || ScheduleSource::TimeWindows {
            windows: vec![
                hares_types::TimeWindow::new(hares_types::DayFilter::Any, 0, 1, 21.0),
                hares_types::TimeWindow::new(hares_types::DayFilter::Any, 2, 3, 21.0),
            ],
            default: None,
            rng_state: None,
        };
        controlled.core.hvac.thermostat_fsm.heating_setpoint_source = Some(recovering_schedule());
        reference.core.hvac.thermostat_fsm.heating_setpoint_source = Some(recovering_schedule());

        controlled
            .apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        controlled
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 500.0,
                degraded: false,
            })
            .unwrap();
        let mut failed_env = make_env(18.0, 5.0, 60);
        failed_env.time_res = ChronoDuration::seconds(900);
        controlled.prepare_control(&failed_env);
        assert_eq!(controlled.update_control(&failed_env), OperatingMode::Off);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        controlled
            .step(&failed_env, Duration::from_secs(60), &mut ports)
            .expect_err("the absent schedule fails this step");

        let mut recovered_env = make_env(18.0, 5.0, 120);
        recovered_env.time_res = ChronoDuration::seconds(900);
        let controlled_kw = prepare_commit_step_kw(&mut controlled, &recovered_env);
        let reference_kw = prepare_commit_step_kw(&mut reference, &recovered_env);
        assert!(reference_kw > 0.0);
        assert_eq!(
            controlled_kw, reference_kw,
            "one-step dispatch must not curtail the step after a failure"
        );
    }

    // --- DR and control signal tests ---

    // DR Moderate: heating setpoint offset = -1°C.
    // The `update_mode` FSM uses the base setpoints for mode transitions, while
    // `resolve_control` uses the DR-adjusted setpoint for load_ratio calculation.
    // Effect: DR reduces the load_ratio, which reduces heating output (lower PLR).
    // At zone=19°C vs base setpoint=21°C, hysteresis=1: load without DR = (21-19)/1 = 2 (full).
    // With DR Moderate (offset=-1): effective_setpoint=20, load = (20-19)/1 = 1 (still full but lower).
    // To observe a partial-load reduction, use zone inside the hysteresis band (19.5°C):
    // no-DR: load=(21-19.5)/1=1.5 → clamped to 1.0 (full); DR: load=(20-19.5)/1=0.5 (part load).
    // The test verifies that DR Moderate reduces the heating output vs the no-DR case.

    // State round-trip must preserve max_oat_supplemental_c.
    #[test]
    fn state_round_trip_preserves_max_oat_supplemental_c() {
        let cfg = heater_config_with(|typed| typed.max_oat_supplemental_c = Some(15.0));
        let environment = env(18.0, 0.0, 0.005);

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);

        let state = eq.save_state().unwrap();
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&state).unwrap();

        assert!(
            (restored.core.max_oat_supplemental_c - 15.0).abs() < 1e-9,
            "max_oat_supplemental_c must survive save/load round-trip; \
             expected 15.0, got {}",
            restored.core.max_oat_supplemental_c,
        );
    }

    #[test]
    fn state_round_trip_preserves_dr_state() {
        use hares_types::{ControlSignal, DRLevel};

        let cfg = heater_config();
        // Zone below heating setpoint so heater is active.
        let environment = env(18.0, 0.0, 0.005);

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Apply a Critical DR event with a 300 s duration.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: Some(300.0),
        })
        .unwrap();

        let saved = eq.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&saved).unwrap();

        assert_eq!(
            restored.core.dr_level,
            DRLevel::Critical,
            "dr_level must survive save/load"
        );
        assert!(
            restored.core.dr_setpoint_offset_c < 0.0,
            "dr_setpoint_offset_c must be negative after Critical DR (heating shed) (got {})",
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

    // ER engagement threshold: with default hysteresis_c=1.0 and
    // er_setpoint_offset = 1.0 * (1.8 - 0.2) = 1.6°C, ER must NOT engage when the
    // zone temp is only one deadband (1.0°C) below setpoint.  The ER threshold
    // sits 0.6°C lower than the HP heating threshold.
    #[test]
    fn er_does_not_engage_at_one_deadband_below_setpoint() {
        // heater_config(): heating_setpoint=21°C, hysteresis=1°C, backup=4 kW.
        // After init: er_setpoint_offset_c = 1.0*(1.8-0.2) = 1.6°C.
        // ER fires only when zone <= 21.0 - 1.6 = 19.4°C.
        // Zone at setpoint - 1.0 = 20.0°C is above 19.4°C → ER must NOT fire on first call.
        let cfg = heater_config();

        // OAT=0°C: below HP lockout (-17.78°C) threshold, so HP is available.
        //          below ER lockout (4.44°C), so ER is temperature-permitted.
        //          below max_oat_supplemental (21°C), so ER is not EnergyPlus-blocked.
        // Init directly at zone=20°C so er_was_on is false -- ER turn-on requires
        // zone <= 19.4°C and er_thermostat_call is false at the start.
        let env_test = env(20.0, 0.0, 0.003); // zone = setpoint - 1.0°C

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env_test).unwrap();

        // First call: er_thermostat_call = (20.0 <= 19.4) = false → ER must not fire.
        let mode = eq.update_control(&env_test);
        assert_eq!(
            mode,
            OperatingMode::HeatingHP,
            "ER must NOT engage when zone ({:.1}°C) is only one deadband below \
             setpoint ({:.1}°C); er_setpoint_offset=1.6°C requires zone <= {:.1}°C",
            env_test.zones[0].temperature_c,
            21.0_f64,
            21.0_f64 - 1.6_f64,
        );
    }

    // ER engagement threshold: zone at 1.7°C below setpoint (19.3°C) is below
    // the 1.6°C er_setpoint_offset threshold (19.4°C). With HP also available,
    // supplemental ER engages simultaneously (HeatingHPAndER).
    #[test]
    fn er_engages_with_hp_when_zone_crosses_er_threshold() {
        // Zone = 21.0 - 1.7 = 19.3°C; er_call_threshold = 21.0 - 1.6 = 19.4°C.
        // HP available (OAT 0°C > -17.78°C); ER temperature-permitted (OAT 0°C < 4.44°C).
        // Zone is below ER threshold on first call so er_thermostat_call=true.
        // With simultaneous HP+ER operation enabled, mode must be HeatingHPAndER.
        let cfg = heater_config();

        let env_test = env(19.3, 0.0, 0.003); // zone = setpoint - 1.7°C

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env_test).unwrap();

        let mode = eq.update_control(&env_test);
        assert_eq!(
            mode,
            OperatingMode::HeatingHPAndER,
            "zone below ER threshold with HP available must select HeatingHPAndER; got {mode:?}",
        );
    }

    #[test]
    fn er_uses_hysteresis_between_turn_on_and_turn_off_thresholds() {
        // Force ER-only thermostat path so the hysteresis behavior is isolated:
        // HP unavailable (high lockout), ER allowed at outdoor=0C, no setpoint lockout.
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(1.6);
            typed.er_hard_lockout_time_s = Some(0.0);
            typed.common.hysteresis_c = Some(1.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(19.3, 0.0, 0)).unwrap();

        // Step 1: below turn-on threshold (21.0 - 1.6 = 19.4C) => ER must engage.
        let mode1 = eq.update_control(&make_env(19.3, 0.0, 0));
        assert_eq!(
            mode1,
            OperatingMode::HeatingER,
            "ER must engage below turn-on threshold"
        );

        // Step 2: above turn-on but below turn-off (19.4 + deadband 1.0 = 20.4C).
        // Hysteresis requires ER to stay on in this band.
        let mode2 = eq.update_control(&make_env(20.0, 0.0, 60));
        assert_eq!(
            mode2,
            OperatingMode::HeatingER,
            "ER must remain on between turn-on and turn-off thresholds"
        );

        // Step 3: above turn-off threshold (19.4 + 1.0 = 20.4C) => ER must turn off.
        let mode3 = eq.update_control(&make_env(21.1, 0.0, 120));
        assert_eq!(
            mode3,
            OperatingMode::Off,
            "ER must turn off once zone exceeds turn-off threshold"
        );
    }

    // OCHRE reference: temp_turn_off = temp_turn_on + temp_deadband = 19.4 + 1.0 = 20.4°C.
    // ER must stay on at 20.0°C (< 20.4) and turn off at 20.5°C (> 20.4).
    #[test]
    fn er_turn_off_threshold_matches_ochre() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(1.6);
            typed.er_hard_lockout_time_s = Some(0.0);
            typed.common.hysteresis_c = Some(1.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(18.0, 0.0, 0)).unwrap();

        // Start with ER running: zone=18°C is well below er_turn_on=19.4°C.
        let mode_start = eq.update_control(&make_env(18.0, 0.0, 0));
        assert_eq!(
            mode_start,
            OperatingMode::HeatingER,
            "ER must engage at 18°C (below er_turn_on=19.4°C)"
        );

        // Zone rises to 20.0°C -- still below OCHRE turn-off (20.4°C): ER must stay on.
        let mode_below_off = eq.update_control(&make_env(20.0, 0.0, 60));
        assert_eq!(
            mode_below_off,
            OperatingMode::HeatingER,
            "ER must stay on at 20.0°C; OCHRE turn-off threshold is 20.4°C (19.4 + 1.0)"
        );

        // Zone rises to 20.5°C -- above OCHRE turn-off (20.4°C): ER must turn off.
        let mode_above_off = eq.update_control(&make_env(20.5, 0.0, 120));
        assert_eq!(
            mode_above_off,
            OperatingMode::Off,
            "ER must turn off at 20.5°C; OCHRE turn-off threshold is 20.4°C (19.4 + 1.0)"
        );
    }

    #[test]
    fn er_was_on_survives_checkpoint_restore() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(1.6);
            typed.er_hard_lockout_time_s = Some(0.0);
            typed.common.hysteresis_c = Some(1.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(18.0, 0.0, 0)).unwrap();

        // Engage ER: zone=18°C is below er_turn_on=19.4°C.
        eq.update_control(&make_env(18.0, 0.0, 0));
        assert!(
            eq.core.er_was_on,
            "er_was_on must be true before checkpoint"
        );

        // Save and restore state.
        let state = eq.save_state().unwrap();
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &make_env(18.0, 0.0, 0)).unwrap();
        restored.load_state(&state).unwrap();

        assert!(
            restored.core.er_was_on,
            "er_was_on must survive checkpoint round-trip"
        );

        // Restored heater must use the turn-off threshold (20.4°C), not the turn-on
        // threshold (19.4°C): at zone=20.0°C it must stay on, not turn off.
        let mode_after_restore = restored.update_control(&make_env(20.0, 0.0, 60));
        assert_eq!(
            mode_after_restore,
            OperatingMode::HeatingER,
            "restored heater must use turn-off threshold (20.4°C); ER must stay on at 20.0°C"
        );
    }

    // H2 regression: DR expiry raises effective setpoint back to base, which must
    // NOT trigger the ER hard lockout. Only a genuine user/thermostat base-setpoint
    // raise should arm the lockout timer.
    #[test]
    fn dr_expiry_does_not_trigger_er_lockout() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(600.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let e = make_env(16.0, 0.0, 0);
        eq.init(&cfg, &e).unwrap();

        // Warm up prev_base_setpoint so it equals the initial base (21°C) --
        // one update_control step with the initial setpoint.
        eq.update_control(&e);

        // Apply DR Critical: effective setpoint drops to 21 + (-3) = 18°C.
        // Base setpoint stays at 21°C -- no lockout should arm here.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: None,
        })
        .unwrap();

        // A few steps while DR is active -- no lockout, setpoint went DOWN.
        for step in 0..3i64 {
            let t = make_env(16.0, 0.0, step * 60);
            eq.update_control(&t);
        }
        assert!(
            eq.core.er_lockout_remaining_s <= 0.0,
            "ER lockout must not arm when DR lowers the effective setpoint; \
             remaining={:.1}",
            eq.core.er_lockout_remaining_s,
        );

        // Revert DR to Normal: effective setpoint jumps back to 21°C.
        // Base setpoint never changed -- lockout must still NOT arm.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Normal,
            duration_s: None,
        })
        .unwrap();
        eq.update_control(&make_env(16.0, 0.0, 3 * 60));

        assert!(
            eq.core.er_lockout_remaining_s <= 0.0,
            "ER lockout must not arm on DR expiry (effective setpoint rebounded \
             to base but base setpoint itself did not change); remaining={:.1}",
            eq.core.er_lockout_remaining_s,
        );
    }

    // Complement to the DR expiry test: an actual thermostat/user base-setpoint
    // raise (not a DR offset) MUST arm the ER hard lockout.
    #[test]
    fn actual_setpoint_raise_triggers_er_lockout() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(600.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let e = make_env(16.0, 0.0, 0);
        eq.init(&cfg, &e).unwrap();

        // One control step to record prev_base_setpoint = 21°C.
        eq.update_control(&e);
        assert!(
            eq.core.er_lockout_remaining_s <= 0.0,
            "lockout must not be active before any setpoint raise"
        );

        // Raise BASE setpoint by +2°C (21 → 23°C) -- this is a genuine raise.
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(23.0),
            cooling_setpoint_c: Some(26.0),
            deadband_c: None,
        })
        .unwrap();

        // Next update_control must detect the raise and arm the lockout.
        eq.update_control(&make_env(16.0, 0.0, 60));

        assert!(
            eq.core.er_lockout_remaining_s > 0.0,
            "ER hard lockout must arm after a genuine base-setpoint raise; \
             remaining={:.1}",
            eq.core.er_lockout_remaining_s,
        );
    }

    /// The OCHRE soft/hard split (HVAC.py:1214-1223): the soft lockout's
    /// time defaults to the HARD lockout's own value, so the soft stage -
    /// the post-hard, zone-still-rising hold - is inert at the default:
    /// the ER engages the step the hard lockout expires, whatever the
    /// zone's trend. The engine hardwired the soft stage's release at
    /// twice the hard time, holding the ER up to twice as long as the
    /// reference on every configured hard lockout.
    #[test]
    fn er_soft_lockout_defaults_to_the_hard_time_and_releases_at_its_expiry() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(600.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let e = make_env(16.0, 0.0, 0);
        eq.init(&cfg, &e).unwrap();

        // One control step records prev_base_setpoint; then the genuine
        // raise arms the hard lockout (600 s).
        eq.update_control(&e);
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(23.0),
            cooling_setpoint_c: Some(26.0),
            deadband_c: None,
        })
        .unwrap();

        // Step the 600 s lockout out at 60 s per step; the zone trend is
        // rising throughout (the env's zone temperature never falls), the
        // trend the soft stage alone holds the ER off on.
        let mut mode_at_expiry = OperatingMode::Off;
        for s in 1..=11i64 {
            let zone_c = 16.0 + 0.01 * s as f64;
            let t = make_env(zone_c, 0.0, s * 60);
            mode_at_expiry = eq.update_control(&t);
        }
        assert!(
            matches!(
                mode_at_expiry,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "with the OCHRE default (soft = hard) the ER must engage the step the \
             hard lockout expires; the hardwired 2x soft release held it; \
             got {mode_at_expiry:?}"
        );
    }

    /// The configured soft time governs the post-hard hold: a soft lockout
    /// beyond the hard one keeps the ER off while the zone rises until the
    /// soft time itself elapses.
    #[test]
    fn er_soft_lockout_time_s_configures_the_post_hard_hold() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(600.0);
            typed.er_soft_lockout_time_s = Some(1800.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let e = make_env(16.0, 0.0, 0);
        eq.init(&cfg, &e).unwrap();
        eq.update_control(&e);
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(23.0),
            cooling_setpoint_c: Some(26.0),
            deadband_c: None,
        })
        .unwrap();

        // 21 raise-steps = 1260 s: the hard lockout (600 s) expired, the
        // old 2x release (1200 s) would have fired too - only the
        // configured soft time (1800 s) still holds the ER.
        for s in 1..=21i64 {
            let zone_c = 16.0 + 0.01 * s as f64;
            let t = make_env(zone_c, 0.0, s * 60);
            let mode = eq.update_control(&t);
            assert!(
                !matches!(
                    mode,
                    OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
                ),
                "the configured soft lockout (1800 s) must hold the ER past the old \
                 2x release at step {s}, got {mode:?}"
            );
        }

        // Step past the soft time: the release fires.
        let mut mode_after_soft = OperatingMode::Off;
        for s in 22..=31i64 {
            let zone_c = 16.0 + 0.01 * s as f64;
            let t = make_env(zone_c, 0.0, s * 60);
            mode_after_soft = eq.update_control(&t);
        }
        assert!(
            matches!(
                mode_after_soft,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "the configured soft lockout must release once its own time elapses \
             (1800 s), got {mode_after_soft:?}"
        );
    }

    /// OCHRE HVAC.py:1217-1223: a soft time below the hard one warns and
    /// clamps up to the hard value - the soft stage can never shorten the
    /// hard lockout.
    #[test]
    fn er_soft_lockout_below_hard_clamps_up_to_hard() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(600.0);
            typed.er_soft_lockout_time_s = Some(0.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let e = make_env(16.0, 0.0, 0);
        eq.init(&cfg, &e).unwrap();
        assert!(
            (eq.core.er_soft_lockout_time_s - 600.0).abs() < 1e-9,
            "a soft time below the hard one must clamp up to the hard value at init, \
             got {}",
            eq.core.er_soft_lockout_time_s
        );
    }

    /// A stage_heating_eirs vector that does not cover the capacity
    /// table's stages fails construction naming the two counts, the
    /// furnace's own contract: the silent clamp reused the last EIR for
    /// every stage past the vector's end. The shape is single-speed
    /// deliberately: the config-level stage_heating_eirs length check
    /// only runs from two speeds up, so a single-stage unit is the
    /// shape only the init check can catch, and the assertion on the
    /// init check's own wording pins which check caught it.
    #[test]
    fn stage_heating_eirs_length_mismatch_fails_construction() {
        let mut typed = heater_typed_config();
        // number_of_speeds stays 1: at two speeds and up the
        // config-level length check fails the mismatch first and this
        // init check never sees it.
        typed.common.stage_heating_eirs = Some(vec![0.30, 0.33, 0.36]);
        let cfg = EquipmentConfig::from_typed(
            "hp_stage_eirs".to_string(),
            "ASHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let e = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let err = eq
            .init(&cfg, &e)
            .expect_err("a 3-EIR table against a 1-stage capacity table must fail construction");
        let msg = err.to_string();
        assert!(
            msg.contains("stage_heating_eirs has 3 element(s)")
                && msg.contains("the heating stage table has 1 stage(s)"),
            "the init check's own construction error must name the two counts; got: {msg}"
        );
    }

    /// An empty stage_heating_eirs table is not a valid stage table: on
    /// a single-capacity mini-split it used to panic the stage
    /// expansion (the base EIR indexed position 0 of the empty table)
    /// before any check could speak; construction fails naming the
    /// field instead.
    #[test]
    fn empty_stage_heating_eirs_fails_construction_not_a_panic() {
        let mut typed = mshp_typed_config(10_000.0);
        typed.common.stage_heating_eirs = Some(Vec::new());
        let cfg = EquipmentConfig::from_typed(
            "mshp_empty_eirs".to_string(),
            "MSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let e = env(18.0, 5.0, 0.004);
        let mut eq = MinisplitHeater::new(cfg.clone());
        let err = eq
            .init(&cfg, &e)
            .expect_err("an empty stage_heating_eirs table is not a valid stage table");
        let msg = err.to_string();
        assert!(
            msg.contains("stage_heating_eirs") && msg.contains("empty"),
            "the construction error must name the field and the empty table; got: {msg}"
        );
    }

    /// An empty stage_heating_capacities_w table is not a valid stage
    /// table either: the config-level length check only runs from two
    /// speeds up, so an empty table at one speed used to build a
    /// zero-stage unit that passed every check; construction fails
    /// naming the field instead.
    #[test]
    fn empty_stage_heating_capacities_fail_construction() {
        let mut typed = heater_typed_config();
        typed.common.heating_capacity_w = None;
        typed.common.stage_heating_capacities_w = Some(Vec::new());
        let cfg = EquipmentConfig::from_typed(
            "hp_empty_capacities".to_string(),
            "ASHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let e = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let err = eq
            .init(&cfg, &e)
            .expect_err("an empty stage_heating_capacities_w table is not a valid stage table");
        let msg = err.to_string();
        assert!(
            msg.contains("stage_heating_capacities_w") && msg.contains("empty"),
            "the construction error must name the field and the empty table; got: {msg}"
        );
    }

    /// The COP telemetry reports the compressor's own coefficient of
    /// performance: the numerator is the heat pump's own delivered gross
    /// heat, never the backup element's. During combined HP+ER operation
    /// the ER's heat rode the numerator while the denominator stayed
    /// compressor-only, and the reported COP could exceed the
    /// compressor's physical COP.
    #[test]
    fn reported_cop_during_combined_mode_is_the_compressors_own() {
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(0.0);
        });

        let e = env(18.0, -5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Force the combined mode: the compressor and the backup element
        // run the same step.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 12_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&e);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let hp_capacity_w = eq
            .telemetry()
            .get(tk::HP_CAPACITY_W)
            .expect("HP_CAPACITY_W must be present");
        let er_capacity_w = eq
            .telemetry()
            .get(tk::ER_CAPACITY_W)
            .expect("ER_CAPACITY_W must be present");
        let compressor_kw = eq
            .telemetry()
            .get(tk::COMPRESSOR_KW)
            .expect("COMPRESSOR_KW must be present");
        let cop = eq.telemetry().get(tk::COP).expect("COP must be present");

        assert!(
            er_capacity_w > 0.0 && hp_capacity_w > 0.0,
            "the forced combined mode must run both stages, hp={hp_capacity_w} er={er_capacity_w}"
        );
        // The telemetry store carries raw watts under the _KW keys (the
        // column layer owns the unit scaling), so the expected COP is the
        // ratio at the store's own units.
        let expected_cop = hp_capacity_w / compressor_kw;
        assert!(
            (cop - expected_cop).abs() < 1e-6,
            "the reported COP must be the HP's own heat over the compressor's draw \
             ({expected_cop:.4}); the ER's heat rode the numerator and reported {cop:.4}"
        );
    }

    // M5 regression: DRLevel::High must set dr_duty_cycle explicitly, preventing
    // a stale value from a prior DR level from leaking in.
    #[test]
    fn dr_level_high_sets_all_dr_fields_consistently() {
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // First set Critical so dr_duty_cycle has a known (possibly modified) value,
        // then switch to High. If High doesn't set dr_duty_cycle the stale Critical
        // value would remain -- this is the M5 bug.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: None,
        })
        .unwrap();

        assert!(
            eq.core.dr_setpoint_offset_c < 0.0,
            "DRLevel::High must set a negative setpoint offset for heating; got {}",
            eq.core.dr_setpoint_offset_c,
        );
        assert!(
            eq.core.dr_load_fraction > 0.0 && eq.core.dr_load_fraction < 1.0,
            "DRLevel::High must set a partial load fraction; got {}",
            eq.core.dr_load_fraction,
        );
        assert!(
            (eq.core.dr_duty_cycle - 1.0).abs() < f64::EPSILON,
            "DRLevel::High must explicitly set dr_duty_cycle = 1.0 (not stale from prior level); \
             got {}",
            eq.core.dr_duty_cycle,
        );
    }

    // COP per AHRI/SEER convention: denominator is compressor-only electric power,
    // excluding fan, ER backup, and pan heater.

    #[test]
    fn cop_excludes_fan_power_from_denominator() {
        // With fan_power_w_per_cfm=0 (no fan) and again with fan>0, verify that
        // the reported COP equals thermal_output / compressor_only, not thermal / total_electric.
        // Config: capacity=8000W, EIR=0.33 → compressor ≈ 2640 W at full load.
        // Identity biquadratic curves (ratio=1), OAT above all lockouts.
        let cfg = heater_config_with(|typed| typed.common.fan_power_w = Some(0.0));
        // OAT=5°C: above ER lockout (4.44°C) so only HP runs, no ER.
        let e = env(18.0, 5.0, 0.003);

        let mut eq_no_fan = ASHPHeater::new(cfg.clone());
        let mut ports_no_fan = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_no_fan.init(&cfg, &e).unwrap();
        eq_no_fan.update_control(&e);
        eq_no_fan
            .step(&e, Duration::from_secs(60), &mut ports_no_fan)
            .unwrap();

        let cop_no_fan = eq_no_fan.telemetry().get(tk::COP).unwrap_or(0.0);
        let electric_kw_no_fan = eq_no_fan.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let thermal_w_no_fan = eq_no_fan
            .telemetry()
            .get(tk::THERMAL_OUTPUT_W)
            .unwrap_or(0.0);

        // With zero fan, total electric = compressor only, so COP = thermal / electric.
        if electric_kw_no_fan > 1e-3 {
            let expected_cop = thermal_w_no_fan / electric_kw_no_fan;
            assert!(
                (cop_no_fan - expected_cop).abs() < 1e-6,
                "with no fan, COP must equal thermal/compressor; expected {expected_cop:.4}, \
                 got {cop_no_fan:.4}"
            );
        }

        // Now add fan power: COP should be higher because denominator is smaller
        // (only compressor, not compressor+fan).
        let cfg_fan = heater_config_with(|typed| typed.common.fan_power_w = Some(500.0));
        let mut eq_fan = ASHPHeater::new(cfg_fan.clone());
        let mut ports_fan = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_fan.init(&cfg_fan, &e).unwrap();
        eq_fan.update_control(&e);
        eq_fan
            .step(&e, Duration::from_secs(60), &mut ports_fan)
            .unwrap();

        let cop_fan = eq_fan.telemetry().get(tk::COP).unwrap_or(0.0);
        let electric_kw_fan = eq_fan.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        // COP must NOT equal thermal / total_electric (which would include fan).
        // Reported COP should be >= no-fan COP because it uses compressor-only denominator.
        if electric_kw_fan > electric_kw_no_fan + 1e-9 {
            // Verify the reported COP is not the total-power COP (which would be lower).
            let total_power_cop =
                ports_fan.thermal[0].sensible_gain_w.abs() / (electric_kw_fan * 1000.0).max(1e-9);
            assert!(
                cop_fan > total_power_cop - 1e-9,
                "COP must be computed from compressor-only power (higher than total-power COP); \
                 compressor_only COP={cop_fan:.4}, total_power COP={total_power_cop:.4}"
            );
        }
    }

    #[test]
    fn cop_is_null_when_heater_is_off() {
        // When the heater is off (no update_control call), compressor_w=0 →
        // the COP is undefined: the core output's COP is None (the output
        // cell null, never a 0.0 sentinel). The telemetry channel keeps the
        // historical 0.0 of a step with no compressor input; it feeds no
        // output column.
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        // Skip update_control so heater stays Off.
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            eq.core_output().performance.cop.is_none(),
            "heater off must give no COP, the cell null"
        );
        assert_eq!(
            eq.telemetry().get(tk::COP),
            Some(0.0),
            "the telemetry channel's historical zero"
        );
        assert_eq!(
            eq.telemetry().get(tk::PART_LOAD_FACTOR),
            Some(1.0),
            "an idle step must clear any compressor part-load degradation"
        );
        assert_eq!(
            eq.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "an idle step must report zero compressor runtime"
        );
    }

    #[test]
    fn ashp_cop_clamped_to_physical_range() {
        // ASHP with pathological cap curve (c0=100 × rated capacity) and
        // identity eir curve produces unbounded COP ~303. Verify the telemetry
        // COP is clamped to the [0.0, 10.0] physical range.
        let mut cfg = heater_config();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[100,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        // Zone below setpoint (18°C < 21°C) → heater runs, OAT above all
        // lockouts → only HP runs.
        let e = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let cop = eq.telemetry().get(tk::COP).unwrap_or(-1.0);
        assert!(
            cop.is_finite() && (0.0..=10.0).contains(&cop),
            "ASHP heating COP must be in [0.0, 10.0], got {cop}"
        );
        // The unclamped COP would be ~303; clamping must have engaged.
        assert!(
            cop < 100.0,
            "COP must have been clamped below 100 (raw ~303), got {cop}"
        );
    }

    #[test]
    fn mshp_typed_init_produces_four_speed_stages() {
        use crate::Equipment;
        use crate::HeatPumpHeaterConfig;
        use crate::config::EquipmentTypedConfig;

        let cfg = HeatPumpHeaterConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(1.0 / 3.0),
                is_mini_split: true,
                ..HeatPumpCommonConfig::default()
            },
            ..Default::default()
        };

        let ec = crate::config::EquipmentConfig::from_typed(
            "MSHP Heater".to_string(),
            HeatPumpHeaterConfig::equipment_type_name().to_string(),
            cfg,
        )
        .unwrap();
        let ec = crate::config::EquipmentConfig::with_payload(
            "MSHP Heater".to_string(),
            "MSHP Heater".to_string(),
            ec.payload.clone(),
        );

        let environment = env(18.0, 0.0, 0.003);
        let mut eq = MinisplitHeater::new(ec.clone());
        eq.init(&ec, &environment).unwrap();

        let n_stages = eq.core.hvac.config.heating_capacities_w.len();
        assert_eq!(
            n_stages, 4,
            "MSHP typed init with single capacity must produce 4 speed stages, got {n_stages}"
        );
    }

    fn mshp_config_with(mutator: impl FnOnce(&mut HeatPumpHeaterConfig)) -> EquipmentConfig {
        use crate::config::EquipmentTypedConfig;
        let mut typed = HeatPumpHeaterConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(0.33),
                is_mini_split: true,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                ..HeatPumpCommonConfig::default()
            },
            crankcase_heater_w: Some(0.0),
            ..Default::default()
        };
        mutator(&mut typed);
        let mut cfg = crate::config::EquipmentConfig::with_payload(
            "MSHP Heater".to_string(),
            "MSHP Heater".to_string(),
            crate::config::EquipmentConfig::from_typed(
                "MSHP Heater".to_string(),
                HeatPumpHeaterConfig::equipment_type_name().to_string(),
                typed,
            )
            .unwrap()
            .payload
            .clone(),
        );
        add_identity_biquadratic_curves(&mut cfg);
        cfg
    }

    #[test]
    fn mshp_default_backup_capacity_is_zero() {
        let cfg = mshp_config_with(|_| {});
        let mut eq = MinisplitHeater::new(cfg.clone());
        let environment = env(18.0, 5.0, 0.003);
        eq.init(&cfg, &environment).unwrap();

        assert_eq!(
            eq.core.backup_capacity_w, 0.0,
            "MSHP without explicit backup must default to 0 W, got {}",
            eq.core.backup_capacity_w
        );
    }

    #[test]
    fn mshp_explicit_backup_capacity_is_respected() {
        let cfg = mshp_config_with(|typed| typed.common.backup_capacity_w = Some(3_000.0));
        let mut eq = MinisplitHeater::new(cfg.clone());
        let environment = env(18.0, 5.0, 0.003);
        eq.init(&cfg, &environment).unwrap();

        assert_eq!(
            eq.core.backup_capacity_w, 3_000.0,
            "MSHP with explicit backup_capacity_w must use that value"
        );
    }

    #[test]
    fn mshp_er_does_not_engage_without_backup_capacity() {
        use hares_types::OperatingMode;
        let cfg = mshp_config_with(|_| {});
        let mut eq = MinisplitHeater::new(cfg.clone());
        // Zone well below setpoint (21°C) and OAT above HP lockout -- HP should run, ER must not.
        let environment = env(15.0, 5.0, 0.003);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let mode = eq.core.operating_mode;
        assert!(
            !matches!(
                mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "MSHP with no backup must never engage ER, but mode was {mode:?}"
        );
    }

    #[test]
    fn gas_backup_fuel_without_explicit_eir_uses_afue80_eir() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
            typed.common.backup_eir = None;
            typed.common.fan_power_w = Some(0.0);
        });

        let environment = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&environment);
        assert_eq!(mode, OperatingMode::HeatingER, "HP must be locked out");
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        // Gas backup at AFUE 80%: fuel_input = capacity / 0.80 = 4000 / 0.80 = 5000 W.
        let expected_fuel_w = 4_000.0 / 0.80;
        let fuel_input_w = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(0.0);
        assert!(
            (fuel_input_w - expected_fuel_w).abs() < 1e-6,
            "gas backup AFUE 80% should produce {expected_fuel_w:.6} W fuel, got {fuel_input_w:.6} W"
        );
        // No electric draw (fan_power_w = 0, backup is gas).
        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(
            electric_w.abs() < 1e-9,
            "gas backup should draw no electric power, got {electric_w:.9} kW"
        );
        // Fuel port must carry the gas consumption.
        assert!(
            (ports.fuel.get(hares_types::FuelType::Gas) - expected_fuel_w).abs() < 1e-6,
            "gas fuel port must carry {expected_fuel_w:.6} W, got {:.6} W",
            ports.fuel.get(hares_types::FuelType::Gas)
        );
    }

    #[test]
    fn gas_backup_fuel_port_contribution_and_no_electric_leak() {
        // ASHP with natural_gas backup: when ER is on, fuel consumption must appear on
        // the fuel port, not the electrical port. Electric port must only include
        // compressor + fan (none here since fan_power_w=0 and HP is locked out).
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(6_000.0);
            typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
            typed.common.backup_eir = None;
            typed.common.fan_power_w = Some(0.0);
        });

        let environment = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 6_000.0,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&environment);
        assert_eq!(
            mode,
            OperatingMode::HeatingER,
            "HP must be locked out by OAT"
        );
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        // fuel_input_w telemetry must be set.
        let fuel_input_w = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(0.0);
        assert!(
            fuel_input_w > 0.0,
            "FUEL_INPUT_W telemetry must be > 0 when gas backup is active"
        );

        // Expected: 6000 W capacity / 0.80 AFUE = 7500 W fuel.
        let expected_fuel_w = 6_000.0 / 0.80;
        assert!(
            (fuel_input_w - expected_fuel_w).abs() < 1e-6,
            "expected {expected_fuel_w:.3} W fuel, got {fuel_input_w:.3} W"
        );

        // Fuel port carries gas consumption.
        let gas_port_w = ports.fuel.get(hares_types::FuelType::Gas);
        assert!(
            (gas_port_w - expected_fuel_w).abs() < 1e-6,
            "gas fuel port must carry {expected_fuel_w:.3} W, got {gas_port_w:.3} W"
        );

        // Electrical port must be zero (no compressor, no fan).
        assert!(
            ports.electrical.load_power_w.abs() < 1e-9,
            "gas backup must not contribute to electrical port, got {:.9} kW",
            ports.electrical.load_power_w
        );

        // core_output.flows.fuel_w must be Some and match.
        let core_fuel = eq
            .core_output()
            .flows
            .fuel_w
            .as_ref()
            .expect("fuel_w must be Some");
        assert_eq!(core_fuel.fuel_type, hares_types::FuelType::Gas);
        assert!(
            (core_fuel.consumption_w - expected_fuel_w).abs() < 1e-6,
            "core_output fuel_w must be {expected_fuel_w:.3} W, got {:.3} W",
            core_fuel.consumption_w
        );

        // Electrical core_output must be zero.
        if let Some(hares_types::ElectricPower::Consumption(kw)) = eq.core_output().flows.electric_w
        {
            assert!(
                kw.abs() < 1e-9,
                "core electric_w must be zero for gas-only backup, got {kw:.9} kW"
            );
        }
    }

    // Bug 1: HP lockout hysteresis prevents chatter when OAT oscillates near threshold.
    // Once HP is available (OAT >= lockout_temp), it must stay available until OAT drops
    // below (lockout_temp - hysteresis), not just below lockout_temp.
    #[test]
    fn hp_lockout_hysteresis_prevents_chatter() {
        use super::super::constants::DEFAULT_HP_LOCKOUT_HYSTERESIS_C;
        let lockout_c = -10.0_f64;
        let cfg = heater_config_with(|typed| typed.hp_lockout_temp_c = Some(lockout_c));

        // Start HP available: OAT above lockout.
        let e_above = env(18.0, lockout_c + 1.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e_above).unwrap();
        assert!(eq.core.hp_available, "HP must be available above lockout");

        // Drop OAT to just below lockout (within hysteresis band): HP must still be available.
        let oat_in_band = lockout_c - DEFAULT_HP_LOCKOUT_HYSTERESIS_C * 0.5;
        let e_in_band = env(18.0, oat_in_band, 0.003);
        eq.update_control(&e_in_band);
        assert!(
            eq.core.hp_available,
            "HP must remain available when OAT ({oat_in_band:.2}°C) is within hysteresis band \
             (lockout {lockout_c:.2}°C - hysteresis {DEFAULT_HP_LOCKOUT_HYSTERESIS_C:.2}°C)"
        );

        // Drop OAT below the full hysteresis band: HP must now lock out.
        let oat_below = lockout_c - DEFAULT_HP_LOCKOUT_HYSTERESIS_C - 0.1;
        let e_below = env(18.0, oat_below, 0.003);
        eq.update_control(&e_below);
        assert!(
            !eq.core.hp_available,
            "HP must lock out when OAT ({oat_below:.2}°C) is below \
             lockout - hysteresis ({:.2}°C)",
            lockout_c - DEFAULT_HP_LOCKOUT_HYSTERESIS_C
        );
    }

    // Bug 3: ER soft lockout must release after er_hard_lockout_time_s * 2
    // even if zone temperature keeps rising indefinitely.
    #[test]
    fn er_soft_lockout_releases_after_timeout() {
        let lockout_s = 60.0_f64;
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(lockout_s);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(15.0, 0.0, 0)).unwrap();

        // Raise setpoint to arm the hard lockout.
        eq.core
            .hvac
            .apply_control_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: None,
            })
            .ok();

        // Steps: keep zone rising each step so soft lockout would normally hold.
        // At t = lockout_s * 2 + some steps, the timeout must release it.
        let max_steps = (lockout_s * 3.0 / 60.0) as i64 + 5;
        let mut released = false;
        for step in 0..max_steps {
            // Zone keeps rising: 15 + 0.05 * step to simulate HP winning.
            let zone_c = 15.0 + 0.05 * step as f64;
            let t = make_env(zone_c, 0.0, step * 60);
            let mode = eq.update_control(&t);
            if matches!(
                mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ) {
                released = true;
                break;
            }
        }
        assert!(
            released,
            "ER soft lockout must release after er_hard_lockout_time_s * 2 ({:.0}s) \
             even when zone temperature keeps rising",
            lockout_s * 2.0,
        );
    }

    // Full ER lockout sequence integration test: exercises hard lockout → soft
    // lockout with plateaued temp → release on decline. Verifies parity with
    // OCHRE behaviour (HVAC.py:1338 uses non-strict >= for zone_rising). The
    // soft stage is configured explicitly (an explicit soft time beyond the
    // hard one; the default soft = hard makes the stage inert).
    #[test]
    fn er_full_lockout_sequence_hard_lockout_soft_lockout_plateau_release() {
        let lockout_s = 60.0_f64;
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(lockout_s);
            typed.er_soft_lockout_time_s = Some(lockout_s * 2.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(16.5, 0.0, 0)).unwrap();

        // === Phase 1: Hard lockout ===
        // Raise setpoint from 18°C to 21°C (+3°C > 0.1°C threshold).
        eq.core
            .hvac
            .apply_control_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: None,
            })
            .ok();

        // t=0s: hard lockout armed, zone temp at initial value.
        let mode_hard = eq.update_control(&make_env(16.5, 0.0, 0));
        assert!(
            !matches!(
                mode_hard,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be blocked during hard lockout, got {mode_hard:?}"
        );

        // === Phase 2: Soft lockout with plateaued zone temp ===
        // t=60s: hard lockout just expired (60s lockout for 60s step),
        // zone temperature plateaued at 16.5°C (equal to prev, so zone_rising is true
        // under >= comparison; with > the old behaviour would be zone_rising = false
        // and ER would release one timestep early). ER must remain blocked.
        let mode_plateau = eq.update_control(&make_env(16.5, 0.0, 60));
        assert!(
            !matches!(
                mode_plateau,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must stay off under soft lockout while zone temp is plateaued, \
             got {mode_plateau:?}"
        );

        // === Phase 3: Release on decline ===
        // t=120s: zone temperature declining from 16.5°C to 16.0°C.
        // This is a genuine decline (not just plateau/rise), so soft lockout clears.
        let mode_release = eq.update_control(&make_env(16.0, 0.0, 120));
        assert!(
            matches!(
                mode_release,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be allowed once zone temp declines, got {mode_release:?}"
        );
    }

    /// Runs one full control cycle (prepare then commit) and returns the mode.
    fn prepare_and_commit(eq: &mut ASHPHeater, e: &EnvironmentState) -> OperatingMode {
        eq.prepare_control(e);
        eq.update_control(e)
    }

    /// A heater whose heat pump is locked out (so ER is the only heat source),
    /// with the given ER hard/soft lockout times and a heating setpoint of 18 C.
    fn er_lockout_heater_config(hard_lockout_s: f64, soft_lockout_s: f64) -> EquipmentConfig {
        heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(hard_lockout_s);
            typed.er_soft_lockout_time_s = Some(soft_lockout_s);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        })
    }

    /// Raises the base heating setpoint, arming the ER hard lockout.
    fn raise_heating_setpoint(eq: &mut ASHPHeater, heating_c: f64) {
        eq.core
            .hvac
            .apply_control_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(heating_c),
                cooling_setpoint_c: Some(26.0),
                deadband_c: None,
            })
            .expect("the test setpoint raise must be accepted");
    }

    // The preparation pass must not touch the ER lockout clocks: the pair of
    // passes runs once per timestep, so a committing preparation would burn
    // two timesteps of lockout per step and make the soft release unreachable.
    #[test]
    fn er_lockout_clocks_advance_once_per_prepare_and_commit_cycle() {
        // Keep the timeout beyond the declining step so the final assertion
        // isolates natural release rather than accepting a simultaneous timeout.
        let cfg = er_lockout_heater_config(120.0, 300.0);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(16.0, 0.0, 0)).unwrap();

        // Raise the setpoint to arm the 120 s hard lockout.
        raise_heating_setpoint(&mut eq, 21.0);

        // Cycle 1 (t=0, plateau 16 C): the committing pass arms the 120 s
        // lockout and advances it exactly once, to 60 s. A preparation pass
        // that committed would arm and advance it in Step 1c instead.
        eq.prepare_control(&make_env(16.0, 0.0, 0));
        assert_eq!(
            eq.core.er_lockout_remaining_s, 0.0,
            "prepare_control must not arm or advance the hard lockout clock"
        );
        assert_eq!(eq.core.soft_lockout_elapsed_s, 0.0);
        let mode_hard = eq.update_control(&make_env(16.0, 0.0, 0));
        assert!(
            !matches!(
                mode_hard,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be blocked during hard lockout, got {mode_hard:?}"
        );
        assert_eq!(
            eq.core.er_lockout_remaining_s, 60.0,
            "one commit must advance the hard clock exactly once"
        );
        assert_eq!(
            eq.core.soft_lockout_elapsed_s, 60.0,
            "the soft clock mirrors the hard stage once per cycle"
        );

        // Cycle 2 (t=60, plateau): preparation must leave both clocks where
        // the commit left them; the commit then advances them once.
        eq.prepare_control(&make_env(16.0, 0.0, 60));
        assert_eq!(
            eq.core.er_lockout_remaining_s, 60.0,
            "prepare_control must not advance the hard lockout clock"
        );
        assert_eq!(
            eq.core.soft_lockout_elapsed_s, 60.0,
            "prepare_control must not advance the soft lockout clock"
        );
        let mode_plateau = eq.update_control(&make_env(16.0, 0.0, 60));
        assert!(
            !matches!(
                mode_plateau,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "a plateau must hold the soft lockout, got {mode_plateau:?}"
        );
        assert_eq!(eq.core.er_lockout_remaining_s, 0.0);
        assert_eq!(eq.core.soft_lockout_elapsed_s, 120.0);

        // Cycle 3 (t=120, still plateau): the soft timeout has not arrived.
        let mode_plateau2 = prepare_and_commit(&mut eq, &make_env(16.0, 0.0, 120));
        assert!(
            !matches!(
                mode_plateau2,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "a plateau must hold the soft lockout until its timeout, got {mode_plateau2:?}"
        );
        assert_eq!(eq.core.soft_lockout_elapsed_s, 180.0);

        // Cycle 4 (t=180, declining): the first declining step releases the
        // soft lockout naturally.
        let mode_release = prepare_and_commit(&mut eq, &make_env(15.5, 0.0, 180));
        assert!(
            matches!(
                mode_release,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "the first declining step must release the soft lockout, got {mode_release:?}"
        );
    }

    #[test]
    fn standby_override_releases_er_before_normal_control_resumes() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(0.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(1.6);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(18.0, 0.0, 0)).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingER,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&make_env(18.0, 0.0, 0)),
            OperatingMode::HeatingER
        );

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Standby,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&make_env(20.0, 0.0, 60)),
            OperatingMode::Off
        );

        // At 20 C the compressor is locked out and ER is above its 19.4 C
        // turn-on threshold. Normal control can re-engage ER here only if
        // Standby left the previous ER call latched.
        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        assert_eq!(
            eq.update_control(&make_env(20.0, 0.0, 120)),
            OperatingMode::Off,
            "with the compressor locked out, normal control must not resurrect ER above its turn-on threshold"
        );
    }

    #[test]
    fn grid_emergency_releases_er_before_normal_control_resumes() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(0.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(1.6);
            typed.common.hysteresis_c = Some(1.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(18.0, 0.0, 0)).unwrap();

        // ER engages at 18 C (below turn-on 19.4 C) with the compressor
        // locked out at outdoor 0 C.
        assert_eq!(
            eq.update_control(&make_env(18.0, 0.0, 0)),
            OperatingMode::HeatingER
        );
        assert!(eq.core.er_was_on);

        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();
        let off_env = make_env(18.0, 0.0, 60);
        assert_eq!(eq.update_control(&off_env), OperatingMode::Off);
        assert!(
            !eq.core.er_was_on,
            "GridEmergency must release the ER latch"
        );
        assert_eq!(
            eq.core.last_er_off_at,
            Some(off_env.current_time),
            "GridEmergency must stamp the ER off time"
        );

        // Release to Normal at 20 C, inside the ER hysteresis band
        // (19.4..20.4 C) with the compressor locked out. ER may resume here
        // only if the grid emergency left the previous ER call latched.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Normal,
            duration_s: None,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&make_env(20.0, 0.0, 120)),
            OperatingMode::Off,
            "with the compressor locked out, normal control must not resurrect ER inside the hysteresis band"
        );
        assert!(!eq.core.er_was_on);
    }

    // `er_was_on` and `last_er_off_at` are committed control state: the
    // preparation pass must not latch them, so an interleaved Step 2 actor
    // signal is evaluated against the committed pre-step state.
    #[test]
    fn er_was_on_and_last_er_off_at_commit_only_in_update_control() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(0.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(1.6);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(18.0, 0.0, 0)).unwrap();

        // ER turns on: zone 18 C is below er_turn_on = 21 - 1.6 = 19.4 C.
        eq.prepare_control(&make_env(18.0, 0.0, 0));
        assert!(
            !eq.core.er_was_on,
            "prepare_control must not latch er_was_on"
        );
        let mode_on = eq.update_control(&make_env(18.0, 0.0, 0));
        assert!(matches!(
            mode_on,
            OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
        ));
        assert!(eq.core.er_was_on, "update_control commits er_was_on");

        // ER turns off: zone 21 C is above er_turn_off = 20.4 C.
        eq.prepare_control(&make_env(21.0, 0.0, 60));
        assert!(
            eq.core.er_was_on,
            "prepare_control must not clear er_was_on"
        );
        assert!(eq.core.last_er_off_at.is_none());
        let mode_off = eq.update_control(&make_env(21.0, 0.0, 60));
        assert!(!matches!(
            mode_off,
            OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
        ));
        assert!(!eq.core.er_was_on, "update_control commits er_was_on off");
        assert_eq!(
            eq.core.last_er_off_at,
            Some(make_env(21.0, 0.0, 60).current_time),
            "update_control stamps the ER off time"
        );
    }

    // An active soft lockout must survive a checkpoint round-trip exactly as a
    // continuous run does. The preparation marker is transient, so no
    // checkpoint version changes.
    #[test]
    fn active_soft_lockout_survives_checkpoint_restore_like_a_continuous_run() {
        let cfg = er_lockout_heater_config(60.0, 240.0);

        let mut continuous = ASHPHeater::new(cfg.clone());
        continuous.init(&cfg, &make_env(16.0, 0.0, 0)).unwrap();
        raise_heating_setpoint(&mut continuous, 21.0);

        // Two cycles bring the unit into an active soft lockout.
        prepare_and_commit(&mut continuous, &make_env(16.0, 0.0, 0));
        prepare_and_commit(&mut continuous, &make_env(16.0, 0.0, 60));
        assert!(
            continuous.core.er_soft_lockout,
            "the unit must be in an active soft lockout before the checkpoint"
        );

        let saved = continuous.save_state().unwrap();
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &make_env(16.0, 0.0, 60)).unwrap();
        restored.load_state(&saved).unwrap();

        // Both continue through the same plateau then a declining step.
        let envs = [
            make_env(16.0, 0.0, 120),
            make_env(16.0, 0.0, 180),
            make_env(15.0, 0.0, 240),
            make_env(15.0, 0.0, 300),
        ];
        for e in envs {
            let continuous_mode = prepare_and_commit(&mut continuous, &e);
            let restored_mode = prepare_and_commit(&mut restored, &e);
            assert_eq!(
                continuous_mode, restored_mode,
                "the restored soft lockout must match the continuous run at {}",
                e.current_time
            );
            assert_eq!(
                continuous.core.soft_lockout_elapsed_s, restored.core.soft_lockout_elapsed_s,
                "the soft clock must match at {}",
                e.current_time
            );
            assert_eq!(
                continuous.core.er_soft_lockout, restored.core.er_soft_lockout,
                "the soft latch must match at {}",
                e.current_time
            );
            assert_eq!(
                continuous.core.er_was_on, restored.core.er_was_on,
                "the ER latch must match at {}",
                e.current_time
            );
        }
    }

    // Preparation is idempotent within a timestep: a repeated pass at the
    // same instant must not re-read a stateful schedule source.
    #[test]
    fn prepare_control_resolves_the_schedule_once_per_timestep() {
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        eq.core.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });

        eq.prepare_control(&e);
        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.core.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "a repeated preparation at the same timestep must not re-read the schedule"
        );
        assert!(!eq.core.hvac.has_control_error());

        eq.update_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.core.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "the committing pass must consume the prepared schedule without reading it again"
        );
    }

    #[test]
    fn checkpoint_restore_requires_fresh_schedule_preparation() {
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.core.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        let checkpoint = eq.save_state().unwrap();

        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.core.hvac.thermostat_fsm.heating_setpoint_source),
            1
        );
        eq.load_state(&checkpoint).unwrap();
        eq.prepare_control(&e);

        assert_eq!(
            shared_source_cursor(&eq.core.hvac.thermostat_fsm.heating_setpoint_source),
            2,
            "a restore must clear the replaced run's preparation marker"
        );
    }

    #[test]
    fn prepare_control_defers_hp_availability_and_speed_staging_to_commit() {
        let cfg = heater_config_with(|typed| {
            typed.common.number_of_speeds = 2;
            typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(0.0);
            typed.hp_lockout_temp_c = Some(0.0);
        });
        let e = make_env(17.9, 5.0, 60);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(18.0, -5.0, 0)).unwrap();
        eq.core.hvac.runtime.prev_zone_temp_c = Some(18.0);
        eq.core.hvac.runtime.time_at_current_speed_s = eq.core.hvac.config.min_time_per_speed_s;
        assert!(!eq.core.hp_available);

        eq.prepare_control(&e);

        assert!(
            !eq.core.hp_available,
            "preparation must leave the HP availability transition for the commit"
        );
        assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
        assert_eq!(
            eq.core.hvac.runtime.time_at_current_speed_s, eq.core.hvac.config.min_time_per_speed_s,
            "preparation must not reset the committed speed dwell timer"
        );
        assert_eq!(eq.core.hvac.runtime.prev_zone_temp_c, Some(18.0));

        eq.update_control(&e);
        assert!(eq.core.hp_available);
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, 1,
            "the committing pass escalates after the dwell with the zone still declining"
        );
        assert_eq!(eq.core.hvac.runtime.time_at_current_speed_s, 0.0);
    }

    // A schedule error recorded during preparation fails the committing pass
    // closed: it returns Off without re-reading the schedule or moving any ER,
    // staging, or FSM state, and `step()` surfaces the error.
    #[test]
    fn partial_schedule_failure_in_prepare_control_fails_closed_in_update_control() {
        let cfg = heater_config();
        let e = env(18.0, 5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // A healthy cycle commits live control state to compare against.
        prepare_and_commit(&mut eq, &e);

        // Heating resolves but cooling fails: the pair is partial, so
        // preparation stays incomplete and the error is parked for step().
        eq.core.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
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
            "prepare_control must record the cooling read failure"
        );
        assert_eq!(
            shared_source_cursor(&eq.core.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "preparation reads the heating source once"
        );

        let er_lockout = eq.core.er_lockout_remaining_s;
        let soft_elapsed = eq.core.soft_lockout_elapsed_s;
        let er_was_on = eq.core.er_was_on;
        let last_er_off = eq.core.last_er_off_at;
        let prev_zone = eq.core.prev_zone_temp_c;
        let prev_base = eq.core.prev_base_setpoint;
        let hp_available = eq.core.hp_available;
        let last_speed = eq.core.hvac.runtime.last_speed_index;

        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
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
        assert_eq!(
            eq.core.er_lockout_remaining_s, er_lockout,
            "no ER lockout clock moves"
        );
        assert_eq!(
            eq.core.soft_lockout_elapsed_s, soft_elapsed,
            "no soft lockout clock moves"
        );
        assert_eq!(eq.core.er_was_on, er_was_on, "no ER latch moves");
        assert_eq!(eq.core.last_er_off_at, last_er_off, "no ER off-time moves");
        assert_eq!(eq.core.prev_zone_temp_c, prev_zone, "no zone history moves");
        assert_eq!(
            eq.core.prev_base_setpoint, prev_base,
            "no setpoint history moves"
        );
        assert_eq!(
            eq.core.hp_available, hp_available,
            "no HP availability moves"
        );
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, last_speed,
            "no speed stage moves"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let err = eq
            .step(&e, Duration::from_secs(60), &mut ports)
            .unwrap_err();
        assert!(
            err.to_string().contains("schedule source data is empty"),
            "step must surface the recorded schedule error, got: {err}"
        );
    }

    // Bug 4: effective_load scaling must not scale ER power; ER is on/off only.
    // With a DutyCycle=0.5 control signal, HP power should halve but ER power stays full.
    #[test]
    fn duty_cycle_scaling_does_not_reduce_er_power() {
        let backup_capacity_w = 4_000.0_f64;
        let backup_eir = 1.0_f64;
        let er_full_w = backup_capacity_w * backup_eir;

        // Force ER-only mode: HP locked out, ER allowed.
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(backup_capacity_w);
            typed.common.backup_eir = Some(backup_eir);
            typed.common.fan_power_w = Some(0.0);
        });

        let e = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&e);
        assert_eq!(mode, OperatingMode::HeatingER, "must be ER-only");

        // Apply 50% duty cycle -- this should NOT scale ER.
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: None,
            component: None,
        })
        .unwrap();
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(
            (electric_w - er_full_w).abs() < 10.0,
            "ER power must remain full ({er_full_w:.3} W) even with 50% duty cycle; \
             got {electric_w:.3} W"
        );
    }

    /// A zero duty cycle curtails the compressor and blower but not the on/off
    /// ER element. The combined mode stays active on ER heat alone, so its
    /// compressor runtime and COP must reflect the absent compressor draw rather
    /// than the selected mode or the pre-curtailment duty.
    #[test]
    fn fully_curtailed_combined_mode_reports_zero_compressor_runtime() {
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(0.0);
        });
        let environment = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 12_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&environment),
            OperatingMode::HeatingHPAndER
        );
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_KW), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
        assert!(
            eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0) > 0.0,
            "the on/off ER element must remain active under compressor curtailment"
        );
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::HeatingHPAndER),
            "ER heat keeps the combined mode active even with the compressor off"
        );
        assert!(eq.core_output().performance.cop.is_none());
        assert_eq!(
            eq.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "a fully curtailed compressor has no runtime even while ER heat continues"
        );

        // Restore has no compressor-draw field to reconstruct COP from. The
        // combined mode must not manufacture a zero COP for this curtailed step.
        let state = eq.save_state().unwrap();
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.core_output().state.operating_mode,
            Some(OperatingMode::HeatingHPAndER)
        );
        assert_eq!(restored.core_output().performance.cop, None);
        assert_eq!(restored.telemetry().get(tk::PART_LOAD_FACTOR), Some(1.0));
        assert_eq!(restored.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
    }

    // Resistive defrost is a protective, deterministic draw: like ER it must
    // NOT be scaled by duty-cycle curtailment. With a DutyCycle=0.5 control and
    // discrete resistive defrost active (compressor+fan+ER all zero), the unit
    // draw must equal the full defrost element power, not half (and previously
    // the defrost draw was dropped from electric_w entirely in this branch).
    #[test]
    fn duty_cycle_scaling_does_not_reduce_resistive_defrost_draw() {
        use crate::hvac::heat_pump::defrost::{DefrostCycleState, DefrostStrategy};

        const DEFROST_ELEMENT_W: f64 = 3_000.0;
        const DEFROST_CONTROL_W: f64 = 200.0;
        let defrost_w = DEFROST_ELEMENT_W + DEFROST_CONTROL_W;

        let run = |duty: f64| -> (f64, f64) {
            let cfg = heater_config_with(|typed| {
                // HP-only: no backup ER, no fan, so the defrost element is the
                // only draw during discrete resistive defrost.
                typed.common.backup_capacity_w = Some(0.0);
                typed.common.fan_power_w = Some(0.0);
                typed.defrost = DefrostConfig {
                    strategy: DefrostStrategy::Resistive,
                    resistive_defrost_capacity_w: DEFROST_ELEMENT_W,
                    defrost_power_w: DEFROST_CONTROL_W,
                    ..DefrostConfig::default()
                };
            });
            let e = env(18.0, 0.0, 0.005);
            let mut eq = ASHPHeater::new(cfg.clone());
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.init(&cfg, &e).unwrap();
            let mode = eq.update_control(&e);
            assert_eq!(mode, OperatingMode::HeatingHP, "must be HP-only mode");

            // Force the discrete defrost FSM into Defrosting for this step.
            eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
            eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;

            eq.apply_control(&ControlSignal::DutyCycle {
                on_fraction: duty,
                period_s: None,
                component: None,
            })
            .unwrap();
            eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
            (
                eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0),
                eq.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap_or(-1.0),
            )
        };

        let (full_w, full_q) = run(1.0);
        let (curtailed_w, curtailed_q) = run(0.5);
        assert!(
            (full_w - defrost_w).abs() < 10.0,
            "uncurtailed resistive defrost draw must be {defrost_w:.3} W; got {full_w:.3}"
        );
        assert!(
            (curtailed_w - defrost_w).abs() < 10.0,
            "resistive defrost draw must remain {defrost_w:.3} W under 50% duty cycle \
             (protective on/off element, like ER); got {curtailed_w:.3} kW"
        );
        // Defrost element is resistive: Q stays exactly zero in both cases.
        assert_eq!(full_q, 0.0, "resistive defrost must produce Q == 0");
        assert_eq!(curtailed_q, 0.0, "resistive defrost must produce Q == 0");
    }

    // Telemetry OPERATING_MODE must use the canonical OperatingMode::as_code()
    // encoding — the single source of truth shared with the CSV "Mode" columns.
    // (The legacy parallel HVAC encoding 3/4/5 for HP/HP+ER/ER is deleted.)
    #[test]
    fn telemetry_operating_mode_uses_canonical_as_code_encoding() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0); // HP locked out at OAT 0 → ER-only
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });
        let e = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        let mode = eq.update_control(&e);
        assert_eq!(mode, OperatingMode::HeatingER);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let code = eq.telemetry().get(tk::OPERATING_MODE);
        assert_eq!(
            code,
            Some(OperatingMode::HeatingER.as_code()),
            "telemetry mode code must be OperatingMode::as_code() (HeatingER = 8)"
        );
        assert_eq!(code, Some(8.0));
        assert_eq!(
            eq.core_output().state.operating_mode.map(|m| m.as_code()),
            code,
            "telemetry and CoreOutput must agree on the canonical encoding"
        );
    }

    // Bug 5: first call to update_control must never trigger ER hard lockout
    // even when new() initializes prev_base_setpoint to NEG_INFINITY.
    #[test]
    fn first_call_does_not_trigger_spurious_er_lockout() {
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(600.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });

        // Do NOT call init() -- use new() directly so prev_base_setpoint = NEG_INFINITY.
        // Then call init() which sets it to the actual setpoint, then update_control.
        let mut eq = ASHPHeater::new(cfg.clone());
        let e = make_env(16.0, 0.0, 0);
        eq.init(&cfg, &e).unwrap();

        // First control call -- must not trigger lockout.
        let mode = eq.update_control(&e);
        assert!(
            eq.core.er_lockout_remaining_s <= 0.0,
            "first update_control must not trigger ER hard lockout (prev_base_setpoint \
             initialized to NEG_INFINITY); remaining={:.1}",
            eq.core.er_lockout_remaining_s,
        );
        assert!(
            matches!(
                mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ),
            "ER must be allowed on first call; got {mode:?}"
        );
    }

    // PowerLimit must shed ER (on/off) before scaling the compressor (modulatable).
    // With HP+ER both running (forced via ModeOverride), a limit below total but
    // above HP+fan must zero ER and leave compressor power unchanged.
    #[test]
    fn power_limit_sheds_er_before_scaling_compressor() {
        let backup_capacity_w = 4_000.0_f64;
        let backup_eir = 1.0_f64;

        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(backup_capacity_w);
            typed.common.backup_eir = Some(backup_eir);
            typed.common.fan_power_w = Some(0.0);
        });

        let e = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();

        // Force HP+ER simultaneously via ModeOverride.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 12_000.0,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
            OperatingMode::HeatingHPAndER,
            "setup must produce HP+ER mode"
        );
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let full_electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let full_compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let er_w = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0);

        assert!(
            full_electric_w > 0.0,
            "must have some power draw before limit"
        );
        assert!(er_w > 0.0, "ER must be running in baseline step");

        // A limit halfway between (HP-only) and (HP+ER): shedding ER is sufficient.
        let hp_only_w = full_electric_w - er_w;
        let limit_w = hp_only_w + er_w * 0.5;
        assert!(limit_w < full_electric_w, "limit must be below total");
        assert!(limit_w > hp_only_w, "limit must be above HP-only draw");

        // Apply PowerLimit below total but above HP-only draw; ER must be shed,
        // compressor must remain above zero (not scaled away).
        // Use a fresh heater in the same initial conditions to avoid state drift.
        let mut eq2 = ASHPHeater::new(cfg.clone());
        let mut ports2 = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq2.init(&cfg, &e).unwrap();
        eq2.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq2.apply_control(&ControlSignal::PowerLimit {
            max_power_w: limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq2.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 12_000.0,
            degraded: false,
        })
        .unwrap();
        eq2.update_control(&e);
        eq2.step(&e, Duration::from_secs(60), &mut ports2).unwrap();

        let limited_er_w = eq2.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(f64::NAN);
        let limited_compressor_w = eq2.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let limited_electric_w = eq2.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        assert!(
            limited_er_w.abs() < 1e-6,
            "ER must be shed to 0 under PowerLimit when limit > HP+fan; got {limited_er_w:.6} W"
        );
        assert!(
            limited_compressor_w > 0.0,
            "compressor must not be zeroed when ER shedding alone satisfies the limit; \
             got {limited_compressor_w:.6} kW"
        );
        assert!(
            (limited_compressor_w - full_compressor_w).abs() < 1e-6,
            "compressor must be identical to no-limit baseline when ER shedding is sufficient; \
             baseline {full_compressor_w:.3} kW, limited {limited_compressor_w:.3} kW"
        );
        assert!(
            limited_electric_w <= limit_w + 1e-9,
            "electric_w must not exceed limit after ER shed; \
             electric={limited_electric_w:.4}, limit={limit_w:.4}"
        );
    }

    /// A zero power limit sheds ER and scales the compressor to zero, but the
    /// ground-loop pump remains energized by the compressor call. That pump draw
    /// keeps the combined mode active, so compressor telemetry must come from the
    /// actual compressor draw rather than the mode label.
    #[test]
    fn power_limited_combined_mode_with_loop_pump_reports_zero_compressor_runtime() {
        let mut typed = gshp_typed_config();
        typed.common.backup_capacity_w = Some(4_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(0.0);
        let cfg = EquipmentConfig::from_typed(
            "gshp_power_limited".to_string(),
            "GSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let environment = env(18.0, 5.0, 0.003);
        let mut eq = GshpHeater::new(cfg.clone());
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 0.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 15_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&environment),
            OperatingMode::HeatingHPAndER
        );

        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::COMPRESSOR_KW), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
        assert!(
            eq.telemetry().get(tk::PUMP_POWER_KW).unwrap_or(0.0) > 0.0,
            "the loop pump must stay energized after the compressor is shed"
        );
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::HeatingHP),
            "shedding the zero backup residual canonicalizes the combined mode to HeatingHP"
        );
        assert_eq!(eq.core_output().performance.cop, None);
        assert_eq!(eq.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
    }

    // After the soft lockout timeout fires, ER must remain available even if
    // the zone is still rising -- re-arm must not be possible until elapsed resets.
    #[test]
    fn soft_lockout_stays_released_after_timeout() {
        let lockout_s = 60.0_f64;
        let cfg = heater_config_with(|typed| {
            typed.er_hard_lockout_time_s = Some(lockout_s);
            typed.er_lockout_temp_c = Some(100.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.setpoint.heating_setpoint_c = Some(18.0);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &make_env(15.0, 0.0, 0)).unwrap();

        // Trigger hard lockout via setpoint raise.
        eq.core
            .hvac
            .apply_control_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: None,
            })
            .ok();

        // Advance past hard lockout + twice the hard lockout to guarantee timeout fires.
        // Keep zone rising so soft lockout would re-arm if the bug were present.
        let max_s = (lockout_s * 4.0) as i64;
        let mut released_step: Option<i64> = None;
        for step in 0..=max_s / 60 {
            let zone_c = 15.0 + 0.1 * step as f64;
            let t = make_env(zone_c, 0.0, step * 60);
            let mode = eq.update_control(&t);
            if matches!(
                mode,
                OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
            ) {
                released_step = Some(step);
                break;
            }
        }

        let released_at = released_step.expect("ER must have been released before max_s");

        // After release, continue with zone still rising. ER must stay available.
        for step in (released_at + 1)..=(released_at + 5) {
            let zone_c = 15.0 + 0.1 * step as f64;
            let t = make_env(zone_c, 0.0, step * 60);
            let mode = eq.update_control(&t);
            assert!(
                matches!(
                    mode,
                    OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
                ),
                "ER must remain available after timeout release even with rising zone \
                 (step {step}); got {mode:?}"
            );
        }
    }

    // Sub-consumption telemetry (compressor + fan + ER + pan) must sum to
    // ELECTRIC_KW within 0.1% relative error.
    #[test]
    fn sub_consumption_telemetry_sums_to_electric_w() {
        // Use ModeOverride(HeatingHPAndER) so all four sub-consumption channels
        // are active, which gives the most thorough coverage of the sum invariant.
        let cfg = heater_config_with(|typed| {
            typed.common.fan_power_w = Some(300.0);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
        });

        let e = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        let backup_er_w = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0);
        let pan_heater_w = eq.telemetry().get(tk::PAN_HEATER_KW).unwrap_or(0.0);
        let sub_sum = compressor_w + fan_w + backup_er_w + pan_heater_w;

        assert!(
            electric_w > 0.0,
            "electric_w must be positive for this configuration"
        );
        let rel_err = (sub_sum - electric_w).abs() / electric_w.max(f64::MIN_POSITIVE);
        assert!(
            rel_err < 0.001,
            "sub-consumptions sum {sub_sum:.6} kW must equal electric_w {electric_w:.6} kW \
             within 0.1% (rel_err={rel_err:.2e})"
        );
    }

    /// Validates that all heat-pump heater constants are within physically
    /// correct ranges and match OCHRE / EnergyPlus reference values where
    /// applicable.
    ///
    /// Sources:
    /// - OCHRE HVAC.py lines 1208-1211 (lockout temps, ER setpoint offset)
    /// - OCHRE HVAC.py line 142 (350 CFM/ton heating airflow)
    /// - OCHRE MinisplitASHPHeater attrs: pan_heater_w=0.150, pan_heater_temp=0
    /// - EnergyPlus Engineering Reference: MaxOATSupplemental default = 21°C
    #[test]
    fn test_hp_defaults_are_physically_correct() {
        use super::super::constants::{
            DEFAULT_BACKUP_CAPACITY_W, DEFAULT_BACKUP_EIR, DEFAULT_ER_HARD_LOCKOUT_TIME_S,
            DEFAULT_ER_LOCKOUT_TEMP_C, DEFAULT_ER_SETPOINT_DEADBAND_OFFSET,
            DEFAULT_ER_SETPOINT_OFFSET_MULTIPLIER, DEFAULT_HEATING_CAPACITY_W, DEFAULT_HEATING_EIR,
            DEFAULT_HP_LOCKOUT_HYSTERESIS_C, DEFAULT_HP_LOCKOUT_TEMP_C,
            DEFAULT_MIN_ER_CYCLE_TIME_S, MAX_OAT_SUPPLEMENTAL_C, MSHP_PAN_HEATER_DEFAULT_KW,
            MSHP_PAN_HEATER_DEFAULT_TEMP_C,
        };
        use crate::hvac::hvac_core::AIRFLOW_HEATING_M3_S_PER_W;

        // --- Lockout temperatures (OCHRE HVAC.py line 1208-1209) ---
        // HP lockout: 0°F = -17.78°C
        assert!(
            (DEFAULT_HP_LOCKOUT_TEMP_C - (-17.78)).abs() < 0.01,
            "HP lockout must be -17.78°C (0°F); got {DEFAULT_HP_LOCKOUT_TEMP_C}"
        );
        // ER lockout: 40°F = 4.44°C
        assert!(
            (DEFAULT_ER_LOCKOUT_TEMP_C - 4.44).abs() < 0.01,
            "ER lockout must be 4.44°C (40°F); got {DEFAULT_ER_LOCKOUT_TEMP_C}"
        );
        // HP lockout must be below ER lockout (compressor can run at colder temps than ER)
        const {
            assert!(
                DEFAULT_HP_LOCKOUT_TEMP_C < DEFAULT_ER_LOCKOUT_TEMP_C,
                "HP lockout must be colder than ER lockout"
            );
        }

        // --- ER setpoint offset (OCHRE HVAC.py line 1211: deadband * (1.8 - deadband_offset)) ---
        // With default deadband=1.0, offset = 1.0 * (1.8 - 0.2) = 1.6°C
        let computed_offset =
            1.0 * (DEFAULT_ER_SETPOINT_OFFSET_MULTIPLIER - DEFAULT_ER_SETPOINT_DEADBAND_OFFSET);
        assert!(
            (computed_offset - 1.6).abs() < 0.01,
            "ER setpoint offset with deadband=1.0 must be 1.6°C (OCHRE default); got {computed_offset}"
        );
        assert!(
            (DEFAULT_ER_SETPOINT_OFFSET_MULTIPLIER - 1.8).abs() < 1e-9,
            "ER setpoint offset multiplier must be 1.8 (OCHRE); got {DEFAULT_ER_SETPOINT_OFFSET_MULTIPLIER}"
        );
        assert!(
            (DEFAULT_ER_SETPOINT_DEADBAND_OFFSET - 0.2).abs() < 1e-9,
            "ER deadband offset must be 0.2 (OCHRE deadband_offset default); got {DEFAULT_ER_SETPOINT_DEADBAND_OFFSET}"
        );

        // --- Lockout timers (OCHRE HVAC.py lines 1214, 1229: default 0 minutes) ---
        assert_eq!(
            DEFAULT_ER_HARD_LOCKOUT_TIME_S, 0.0,
            "ER hard lockout must default to 0s (disabled), matching OCHRE"
        );
        assert_eq!(
            DEFAULT_MIN_ER_CYCLE_TIME_S, 0.0,
            "Minimum ER cycle time must default to 0s (disabled), matching OCHRE"
        );

        // --- MAX_OAT_SUPPLEMENTAL_C (EnergyPlus default: 21°C / 69.8°F) ---
        assert!(
            (MAX_OAT_SUPPLEMENTAL_C - 21.0).abs() < 0.01,
            "Max OAT supplemental must be 21°C (EnergyPlus default); got {MAX_OAT_SUPPLEMENTAL_C}"
        );
        // Must be above ER lockout (otherwise supplemental cap is never reached)
        const {
            assert!(
                MAX_OAT_SUPPLEMENTAL_C > DEFAULT_ER_LOCKOUT_TEMP_C,
                "Max OAT supplemental must be above ER lockout"
            );
        }

        // --- Heating airflow (OCHRE HVAC.py line 142: 350 CFM/ton for heating) ---
        // 350 CFM/ton × 4.71947443e-4 m³/s/CFM / 3516.85 W/ton ≈ 4.6969e-5 m³/s/W
        let expected_airflow = 350.0 * 4.719_474_43e-4 / 3516.85;
        assert!(
            (AIRFLOW_HEATING_M3_S_PER_W - expected_airflow).abs() < 1e-8,
            "Heating airflow must match OCHRE 350 CFM/ton = {expected_airflow:.6e} m³/s/W; \
             got {AIRFLOW_HEATING_M3_S_PER_W:.6e}"
        );

        // --- ASHP backup defaults ---
        const {
            assert!(
                DEFAULT_BACKUP_CAPACITY_W > 0.0,
                "ASHP default backup capacity must be positive"
            );
            assert!(
                DEFAULT_BACKUP_CAPACITY_W <= 20_000.0,
                "ASHP default backup capacity is implausibly large"
            );
        }
        assert!(
            (DEFAULT_BACKUP_EIR - 1.0).abs() < 1e-9,
            "Default backup EIR must be 1.0 (electric resistance); got {DEFAULT_BACKUP_EIR}"
        );

        // --- Heating capacity / EIR fallbacks ---
        const {
            assert!(
                DEFAULT_HEATING_CAPACITY_W > 0.0 && DEFAULT_HEATING_CAPACITY_W <= 50_000.0,
                "Default heating capacity must be in [0, 50 kW]"
            );
            assert!(
                DEFAULT_HEATING_EIR > 0.0 && DEFAULT_HEATING_EIR < 1.0,
                "Default heating EIR must be in (0, 1) (COP > 1)"
            );
        }

        // --- Hysteresis band: small positive value preventing rapid cycling ---
        const {
            assert!(
                DEFAULT_HP_LOCKOUT_HYSTERESIS_C > 0.0 && DEFAULT_HP_LOCKOUT_HYSTERESIS_C < 5.0,
                "HP lockout hysteresis must be in (0, 5) degrees C"
            );
        }

        // --- MSHP pan heater (OCHRE MinisplitASHPHeater: 0.150 kW @ 0°C) ---
        assert!(
            (MSHP_PAN_HEATER_DEFAULT_KW - 0.150).abs() < 1e-9,
            "MSHP pan heater must be 0.150 kW (OCHRE default); got {MSHP_PAN_HEATER_DEFAULT_KW}"
        );
        assert!(
            (MSHP_PAN_HEATER_DEFAULT_TEMP_C - 0.0).abs() < 1e-9,
            "MSHP pan heater activation temp must be 0.0°C (OCHRE default); got {MSHP_PAN_HEATER_DEFAULT_TEMP_C}"
        );
    }

    #[test]
    fn hp_lockout_re_enables_when_oat_rises() {
        // HP lockout temp set to -5°C. Start well below to ensure lockout,
        // then step above to verify re-enable.
        // Use OAT=5°C (above default ER lockout 4.44°C) in the warm step so that
        // ER is blocked by temperature, isolating the HP re-enable signal.
        let lockout_c = -5.0_f64;
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(lockout_c);
        });

        let mut eq = ASHPHeater::new(cfg.clone());
        let cold_env = env(18.0, lockout_c - 10.0, 0.003);
        eq.init(&cfg, &cold_env).unwrap();

        // Step 1: OAT well below lockout -- HP must be locked out.
        let mode_cold = eq.update_control(&cold_env);
        assert!(
            !matches!(
                mode_cold,
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
            ),
            "HP must be off when OAT is well below lockout ({lockout_c}°C); got {mode_cold:?}"
        );

        // Step 2: raise OAT to 5°C -- above HP lockout (-5°C) and above ER lockout
        // (4.44°C), so only HP runs.
        let warm_env = env(18.0, 5.0, 0.003);
        let mode_warm = eq.update_control(&warm_env);
        assert_eq!(
            mode_warm,
            OperatingMode::HeatingHP,
            "HP must re-enable once OAT rises above lockout ({lockout_c}°C); got {mode_warm:?}"
        );
    }

    #[test]
    fn sub_consumption_sum_in_er_only_mode() {
        // HP locked out (OAT below lockout), ER active.
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(300.0);
        });

        let e = env(18.0, 0.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        let mode = eq.update_control(&e);
        assert_eq!(mode, OperatingMode::HeatingER, "must be ER-only mode");
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        let backup_er_w = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0);
        let pan_heater_w = eq.telemetry().get(tk::PAN_HEATER_KW).unwrap_or(0.0);
        let sub_sum = compressor_w + fan_w + backup_er_w + pan_heater_w;

        assert!(electric_w > 0.0, "ER-only mode must draw power");
        let rel_err = (sub_sum - electric_w).abs() / electric_w.max(f64::MIN_POSITIVE);
        assert!(
            rel_err < 0.001,
            "sub-consumptions sum {sub_sum:.6} kW must equal electric_w {electric_w:.6} kW \
             within 0.1% in ER-only mode (rel_err={rel_err:.2e})"
        );
    }

    #[test]
    fn sub_consumption_sum_in_hp_only_mode() {
        // Normal HP operation; OAT above ER lockout so no ER fires.
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(300.0);
        });

        // OAT=5°C: above ER lockout (4.44°C) so only HP runs.
        let e = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        let mode = eq.update_control(&e);
        assert_eq!(mode, OperatingMode::HeatingHP, "must be HP-only mode");
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        let backup_er_w = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0);
        let pan_heater_w = eq.telemetry().get(tk::PAN_HEATER_KW).unwrap_or(0.0);
        let sub_sum = compressor_w + fan_w + backup_er_w + pan_heater_w;

        assert!(electric_w > 0.0, "HP-only mode must draw power");
        assert!(
            backup_er_w.abs() < 1e-9,
            "no ER must fire in HP-only mode; got {backup_er_w:.6} kW"
        );
        let rel_err = (sub_sum - electric_w).abs() / electric_w.max(f64::MIN_POSITIVE);
        assert!(
            rel_err < 0.001,
            "sub-consumptions sum {sub_sum:.6} kW must equal electric_w {electric_w:.6} kW \
             within 0.1% in HP-only mode (rel_err={rel_err:.2e})"
        );
    }

    #[test]
    fn defrost_active_adjusts_capacity_and_power() {
        // OAT around -5°C where defrost should be active (humidity and temperature
        // conditions trigger on-demand defrost). Compare HP_CAPACITY_W against a
        // warm-OAT baseline where defrost is inactive.
        let cfg = heater_config();

        // Warm baseline: OAT=10°C, low humidity -- no defrost expected.
        let env_warm = env(18.0, 10.0, 0.002);
        let mut eq_warm = ASHPHeater::new(cfg.clone());
        let mut ports_warm = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_warm.init(&cfg, &env_warm).unwrap();
        eq_warm.update_control(&env_warm);
        eq_warm
            .step(&env_warm, Duration::from_secs(60), &mut ports_warm)
            .unwrap();
        let warm_capacity_w = eq_warm.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let warm_defrost = eq_warm.telemetry().get(tk::DEFROST_ACTIVE).unwrap_or(0.0);
        assert_eq!(warm_defrost, 0.0, "warm OAT must not trigger defrost");

        // Cold defrost case: OAT=-5°C with elevated humidity triggers defrost.
        let env_cold = env(18.0, -5.0, 0.005);
        let mut eq_cold = ASHPHeater::new(cfg.clone());
        let mut ports_cold = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_cold.init(&cfg, &env_cold).unwrap();
        eq_cold.update_control(&env_cold);
        eq_cold
            .step(&env_cold, Duration::from_secs(60), &mut ports_cold)
            .unwrap();
        let cold_defrost = eq_cold.telemetry().get(tk::DEFROST_ACTIVE).unwrap_or(0.0);
        let cold_capacity_w = eq_cold.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);

        assert_eq!(
            cold_defrost, 1.0,
            "OAT=-5°C with humidity must trigger defrost; got DEFROST_ACTIVE={cold_defrost}"
        );
        assert!(
            cold_capacity_w < warm_capacity_w,
            "HP_CAPACITY_W during defrost ({cold_capacity_w:.1} W) must be reduced \
             vs warm-OAT baseline ({warm_capacity_w:.1} W)"
        );

        // Verify the defrost capacity formula at full duty:
        //   hp_capacity = (original * cap_mult - q_defrost).max(0.0) * crf
        // With identity biquadratic curves, warm_capacity_w == pre-defrost capacity.
        // Default crf = 1.0.
        let cap_mult = eq_cold
            .telemetry()
            .get(tk::DEFROST_CAPACITY_MULTIPLIER)
            .expect("DEFROST_CAPACITY_MULTIPLIER must be present");
        let q_defrost = eq_cold
            .telemetry()
            .get(tk::DEFROST_Q_W)
            .expect("DEFROST_Q_W must be present");
        let expected = (warm_capacity_w * cap_mult - q_defrost).max(0.0);
        assert!(
            (cold_capacity_w - expected).abs() < 1e-6,
            "defrost capacity formula mismatch: hp_capacity_w={cold_capacity_w:.6}, \
             expected={expected:.6} (warm_cap={warm_capacity_w:.1} * cap_mult={cap_mult:.6} \
             - q_defrost={q_defrost:.6})"
        );
    }

    #[test]
    fn mshp_never_engages_er_without_explicit_backup() {
        // MSHP default: no backup heat. Even at very cold OAT, ER must never fire.
        let cfg = mshp_config_with(|_| {});

        // Very cold OAT: below all typical lockouts.
        let cold_env = env(18.0, -25.0, 0.003);
        let mut eq = MinisplitHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &cold_env).unwrap();

        for step in 0..5i64 {
            let e = env(18.0 - step as f64 * 0.1, -25.0, 0.003);
            let mode = eq.update_control(&e);
            assert!(
                !matches!(
                    mode,
                    OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
                ),
                "MSHP with no backup must never engage ER at step {step}; got {mode:?}"
            );
            ports.zero();
            eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();
        }
    }

    // When zone temp is well below setpoint (inside the ER supplemental band) and OAT
    // is within the supplemental range, HP and ER must run simultaneously.
    #[test]
    fn hp_and_er_run_simultaneously_in_supplemental_band() {
        // er_setpoint_offset_c=1.6: ER fires when zone < setpoint(21) - 1.6 = 19.4°C.
        // er_lockout_temp_c=4.44: ER allowed when OAT < 4.44°C.
        // hp_lockout_temp_c=-17.78: HP available at OAT=2°C.
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.er_setpoint_offset_c = Some(1.6);
            typed.er_lockout_temp_c = Some(4.44);
            typed.hp_lockout_temp_c = Some(-17.78);
            typed.common.setpoint.heating_setpoint_c = Some(21.0);
            typed.common.hysteresis_c = Some(1.0);
        });

        // Zone at 18°C: well below 19.4°C ER threshold. OAT=2°C: HP available, ER allowed.
        let e = env(18.0, 2.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 16_000.0,
            degraded: false,
        })
        .unwrap();

        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
            OperatingMode::HeatingHPAndER,
            "zone well below ER threshold with HP available must select HeatingHPAndER; got {mode:?}"
        );

        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        let backup_er_w = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0);
        assert!(
            compressor_w > 0.0,
            "HP must contribute compressor power in HeatingHPAndER mode; got {compressor_w:.4} kW"
        );
        assert!(
            backup_er_w > 0.0,
            "ER must contribute backup power in HeatingHPAndER mode; got {backup_er_w:.4} kW"
        );
    }

    // When zone temp is just below setpoint but above the ER offset threshold, only the
    // HP fires -- ER must not engage until the zone drops far enough.
    #[test]
    fn er_does_not_engage_above_er_setpoint_offset() {
        // er_setpoint_offset_c=1.6: ER fires when zone < 21 - 1.6 = 19.4°C.
        // Zone at 20°C is below setpoint(21) but above the 19.4°C ER turn-on threshold.
        // OAT=2°C: HP available, ER temperature gate passes -- only er_thermostat_call blocks it.
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.er_setpoint_offset_c = Some(1.6);
            typed.er_lockout_temp_c = Some(4.44);
            typed.hp_lockout_temp_c = Some(-17.78);
            typed.common.setpoint.heating_setpoint_c = Some(21.0);
            typed.common.hysteresis_c = Some(1.0);
        });

        // Zone at 20°C: below setpoint but above ER turn-on (19.4°C). OAT=2°C.
        let e = env(20.0, 2.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
            OperatingMode::HeatingHP,
            "zone above ER threshold must select HeatingHP only; got {mode:?}"
        );
    }

    // When OAT is below the HP lockout threshold, HP is unavailable and only ER heats.
    #[test]
    fn er_only_when_hp_locked_out() {
        // hp_lockout_temp_c=-17.78: HP locked out at OAT=-20°C.
        // er_lockout_temp_c=4.44: ER allowed at OAT=-20°C.
        // er_setpoint_offset_c=0.0: ER fires any time there is a heating call.
        let cfg = heater_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.er_lockout_temp_c = Some(4.44);
            typed.hp_lockout_temp_c = Some(-17.78);
            typed.common.setpoint.heating_setpoint_c = Some(21.0);
            typed.common.hysteresis_c = Some(1.0);
        });

        let e = env(18.0, -20.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mode = eq.update_control(&e);
        assert_eq!(
            mode,
            OperatingMode::HeatingER,
            "OAT below HP lockout must select HeatingER only; got {mode:?}"
        );
    }

    #[test]
    fn ideal_mode_defrost_clamps_to_post_defrost_ceiling() {
        let rated_cap = 8_000.0_f64;
        let mut cfg = heater_config_with(|typed| {
            typed.common.heating_capacity_w = Some(rated_cap);
        });
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());

        // OAT=0°C with humidity: triggers defrost (below 4.44°C threshold).
        let environment = env(18.0, 0.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);

        // Request full rated capacity via ideal-capacity signal.
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: rated_cap,
            degraded: false,
        })
        .expect("ideal-capacity control accepted");
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let hp_cap = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let defrost_active = eq.telemetry().get(tk::DEFROST_ACTIVE).unwrap_or(0.0);
        let cap_mult = eq
            .telemetry()
            .get(tk::DEFROST_CAPACITY_MULTIPLIER)
            .unwrap_or(1.0);
        let q_defrost = eq.telemetry().get(tk::DEFROST_Q_W).unwrap_or(0.0);

        assert_eq!(
            defrost_active, 1.0,
            "OAT=0°C with humidity must trigger defrost"
        );

        // Post-defrost rated ceiling (crf defaults to 1.0).
        let ceiling = rated_cap * cap_mult - q_defrost;
        assert!(
            ceiling > 0.0,
            "ceiling must be positive; cap_mult={cap_mult}, q_defrost={q_defrost}"
        );
        assert!(
            hp_cap <= ceiling + 1e-6,
            "ideal-mode hp_capacity_w ({hp_cap:.1} W) must not exceed post-defrost \
             rated ceiling ({ceiling:.1} W = {rated_cap} * {cap_mult:.4} - {q_defrost:.1})"
        );
        assert!(
            hp_cap < rated_cap,
            "defrost must reduce capacity below rated; got {hp_cap:.1} W vs rated {rated_cap} W"
        );
    }

    fn electric_w(eq: &ASHPHeater) -> f64 {
        eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0)
    }

    fn compressor_w(eq: &ASHPHeater) -> f64 {
        eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0)
    }

    fn backup_er_w(eq: &ASHPHeater) -> f64 {
        eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0)
    }

    mod continuity_tests;
    mod crankcase_tests;
    mod defrost_power_tests;

    #[test]
    fn defrost_telemetry_fields_emitted() {
        let cfg = heater_config();
        let environment = env(18.0, -5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let defrost_active = eq.telemetry().get(tk::DEFROST_ACTIVE).unwrap_or(0.0);
        assert_eq!(defrost_active, 1.0, "must be in defrost at OAT=-5°C");

        let extra_power = eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W);
        let q_w = eq.telemetry().get(tk::DEFROST_Q_W);
        let cap_mult = eq.telemetry().get(tk::DEFROST_CAPACITY_MULTIPLIER);

        assert!(
            extra_power.is_some(),
            "DEFROST_EXTRA_POWER_W must be present"
        );
        assert!(q_w.is_some(), "DEFROST_Q_W must be present");
        assert!(
            cap_mult.is_some(),
            "DEFROST_CAPACITY_MULTIPLIER must be present"
        );

        // The discrete Accumulating phase meters no average defrost power:
        // the defrost draw belongs to the FSM's events (a forced-Defrosting
        // step pins the event draw below).
        assert_eq!(
            extra_power.unwrap(),
            0.0,
            "defrost extra power must be zero on Accumulating steps: the \
             continuous model's average draw must not stack under the cycle"
        );
        assert!(
            q_w.unwrap() > 0.0,
            "defrost q_w must be positive when active"
        );
        assert!(
            cap_mult.unwrap() > 0.0 && cap_mult.unwrap() < 1.0,
            "defrost capacity multiplier must be in (0, 1); got {:.4}",
            cap_mult.unwrap()
        );

        // A forced-Defrosting step carries the event draw: the continuous
        // model's average extra_power_w concentrated into the event window.
        use crate::hvac::heat_pump::defrost::DefrostCycleState;
        eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
        eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let event_extra = eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0);
        assert!(
            event_extra > 0.0,
            "a Defrosting step must meter the event draw, got {event_extra}"
        );
    }

    #[test]
    fn defrost_telemetry_zero_when_inactive() {
        let cfg = heater_config();
        let environment = env(18.0, 10.0, 0.002);
        let mut eq = ASHPHeater::new(cfg.clone());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let defrost_active = eq.telemetry().get(tk::DEFROST_ACTIVE).unwrap_or(0.0);
        assert_eq!(defrost_active, 0.0, "warm OAT should not trigger defrost");

        assert_eq!(
            eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W),
            Some(0.0),
            "extra power must be 0.0 when defrost inactive"
        );
        assert_eq!(
            eq.telemetry().get(tk::DEFROST_Q_W),
            Some(0.0),
            "q_w must be 0.0 when defrost inactive"
        );
        assert_eq!(
            eq.telemetry().get(tk::DEFROST_CAPACITY_MULTIPLIER),
            Some(1.0),
            "capacity multiplier must be 1.0 when defrost inactive"
        );
        assert_eq!(
            eq.telemetry().get(tk::DEFROST_TIME_FRACTION),
            Some(0.0),
            "defrost time fraction must be 0.0 when defrost inactive"
        );
    }

    #[test]
    fn two_speed_with_single_capacity_errors() {
        let cfg = heater_config_with(|typed| {
            typed.common.number_of_speeds = 2;
            typed.common.heating_capacity_w = Some(8_000.0);
            typed.common.stage_heating_capacities_w = None;
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 5.0, 0.003);
        let result = eq.init(&cfg, &environment);
        assert!(
            result.is_err(),
            "number_of_speeds=2 with only a single heating_capacity_w must return an error"
        );
    }

    #[test]
    fn two_speed_with_matching_stage_vec_succeeds() {
        let cfg = heater_config_with(|typed| {
            typed.common.number_of_speeds = 2;
            typed.common.heating_capacity_w = None;
            typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(0.0);
        });
        let mut eq = ASHPHeater::new(cfg.clone());
        let environment = env(18.0, 5.0, 0.003);
        assert!(
            eq.init(&cfg, &environment).is_ok(),
            "number_of_speeds=2 with a matching 2-element stage_heating_capacities_w must succeed"
        );
    }

    #[test]
    fn checkpoint_thermostat_hysteresis_c() {
        let cfg = heater_config_with(|typed| {
            typed.common.hysteresis_c = Some(1.0);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_lockout_temp_c = Some(100.0);
        });
        let environment = env(16.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Apply a non-default deadband via ThermalSetpoint control.
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: Some(26.0),
            deadband_c: Some(3.0),
        })
        .unwrap();
        assert_eq!(eq.core.hvac.thermostat_fsm.thermostat.hysteresis_c, 3.0);

        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let state = eq.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg.clone());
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
        let cfg = heater_config_with(|typed| {
            typed.common.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_lockout_temp_c = Some(100.0);
        });
        let environment = env(16.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        for _ in 0..10 {
            eq.update_control(&environment);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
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

        let mut restored = ASHPHeater::new(cfg.clone());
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
        let cfg = heater_config_with(|typed| {
            typed.common.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_lockout_temp_c = Some(100.0);
        });
        let environment = env(16.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        eq.core.hvac.thermostat_fsm.min_on_time_s = 120.0;
        eq.core.hvac.thermostat_fsm.min_off_time_s = 180.0;

        eq.update_control(&environment);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        let state = eq.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg.clone());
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
        restored.core.hvac.thermostat_fsm.mode = ThermostatMode::Heating;
        restored.core.hvac.thermostat_fsm.mode_start_at = Some(t0);

        let t60 = t0 + ChronoDuration::seconds(60);
        assert!(
            !restored
                .core
                .hvac
                .thermostat_fsm
                .can_transition_mode(ThermostatMode::Deadband, t60),
            "min_on_time_s=120 must block Heating→Deadband at 60s after restore"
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

        restored.core.hvac.thermostat_fsm.mode = ThermostatMode::Deadband;
        restored.core.hvac.thermostat_fsm.mode_start_at = Some(t120);

        let t180 = t120 + ChronoDuration::seconds(60);
        assert!(
            !restored
                .core
                .hvac
                .thermostat_fsm
                .can_transition_mode(ThermostatMode::Heating, t180),
            "min_off_time_s=180 must block Deadband→Heating at 60s after restore"
        );
        let t300 = t120 + ChronoDuration::seconds(180);
        assert!(
            restored
                .core
                .hvac
                .thermostat_fsm
                .can_transition_mode(ThermostatMode::Heating, t300),
            "min_off_time_s=180 must release at 180s after restore"
        );
    }

    /// A v7 checkpoint round-trips the served heating telemetry at partial
    /// space fractions: a restored unit's persisted thermal output matches
    /// the saved unit's served value, which is the full nameplate at every
    /// positive fraction. Previous-version blobs are refused by the gate.
    #[test]
    fn checkpoint_round_trip_preserves_served_heating_at_partial_fractions() {
        let environment = env(18.0, -5.0, 0.005);
        let full_cfg = ashp_heater_at(1.0);
        let mut full = ASHPHeater::new(full_cfg.clone());
        full.init(&full_cfg, &environment).unwrap();
        full.update_control(&environment);
        let mut full_ports = PortSlots::from_declarations(full.ports());
        full.step(&environment, Duration::from_secs(900), &mut full_ports)
            .unwrap();
        let full_served = full.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);
        assert!(
            full_served > 0.0,
            "fixture: the full-fraction step must serve heat"
        );

        for sf in [0.0, 0.4, 1.0] {
            let cfg = ashp_heater_at(sf);
            let mut source = ASHPHeater::new(cfg.clone());
            source.init(&cfg, &environment).unwrap();
            source.update_control(&environment);
            let mut ports = PortSlots::from_declarations(source.ports());
            source
                .step(&environment, Duration::from_secs(900), &mut ports)
                .unwrap();
            let saved = source.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);
            let expected = if sf > 0.0 { full_served } else { 0.0 };
            assert!(
                (saved - expected).abs() <= 1e-6,
                "sf={sf}: the persisted thermal output must be the served value \
                 (the full nameplate, zero only at a zero fraction): \
                 expected={expected}, saved={saved}"
            );
            let state = source.save_state().unwrap();

            let mut restored = ASHPHeater::new(cfg.clone());
            restored.init(&cfg, &environment).unwrap();
            restored.load_state(&state).unwrap();
            assert_eq!(
                restored
                    .telemetry()
                    .get(tk::THERMAL_OUTPUT_W)
                    .unwrap_or(0.0),
                saved,
                "sf={sf}: restored thermal output must match the saved served value"
            );
            assert_eq!(
                restored.core_output().flows.thermal_output_w,
                Some(saved),
                "sf={sf}: the restored core flow must carry the saved served value"
            );
            hares_types::validate_core_contract(
                restored.descriptor(),
                restored.core_output(),
                &mut Vec::new(),
            )
            .expect("the restored heating output must satisfy the core contract");
        }
    }

    /// A compressor-mode checkpoint restores the persisted PLF instead of
    /// leaving the fresh telemetry placeholder.
    #[test]
    fn checkpoint_restores_compressor_plf_from_duty_and_speed() {
        let mut cfg = heater_config();
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
        let mut environment = env(18.0, 5.0, 0.003);
        environment.time_res = ChronoDuration::minutes(15);
        let mut source = ASHPHeater::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        source
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 4_000.0,
                degraded: false,
            })
            .unwrap();
        assert_eq!(
            source.update_control(&environment),
            OperatingMode::HeatingHP
        );
        source
            .step(
                &environment,
                Duration::from_secs(900),
                &mut PortSlots::from_declarations(source.ports()),
            )
            .unwrap();
        let plf = source.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        assert!((0.0..1.0).contains(&plf), "fixture must be part-load");
        let state = source.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(restored.telemetry().get(tk::PART_LOAD_FACTOR), Some(plf));
        assert_eq!(restored.core.hvac.runtime.plf_state, plf);
    }

    /// Persisted `plf_state` restores exact restore-instant PLF parity for a
    /// two-speed heater with a non-unity custom PLF curve (`0.9` at PLR 1.0)
    /// across both a standalone full-duty step (where the curve applies and
    /// commits `0.9`) and ideal full-on discrete staging (where full-on
    /// operation commits `1.0`).
    #[test]
    fn checkpoint_restores_persisted_plf_for_standalone_full_duty_and_ideal_full_on() {
        let two_stage_cfg = || {
            heater_config_with(|typed| {
                typed.common.heating_eir = Some(0.28);
                typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
                typed.common.stage_heating_eirs = Some(vec![0.33, 0.28]);
                typed.common.backup_capacity_w = Some(5_000.0);
                typed.common.backup_eir = Some(1.0);
                typed.common.number_of_speeds = 2;
                typed.common.is_mini_split = false;
                typed.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedSetpoint);
                typed.common.fan_power_w = Some(200.0);
                typed.common.airflow_m3_s_per_w = Some(4.0e-5);
                typed.common.hysteresis_c = Some(1.0);
                typed.common.duct.dse_heat = Some(1.0);
                typed.common.eir_plr_coefficients =
                    Some("[[0.6,0.3,0.0],[0.6,0.3,0.0]]".to_string());
            })
        };

        let mut standalone_env = env(15.0, 8.0, 0.005);
        standalone_env.time_res = ChronoDuration::minutes(15);
        let standalone_cfg = two_stage_cfg();
        let mut standalone = ASHPHeater::new(standalone_cfg.clone());
        standalone.init(&standalone_cfg, &standalone_env).unwrap();
        assert_eq!(
            standalone.update_control(&standalone_env),
            OperatingMode::HeatingHP
        );
        standalone
            .step(
                &standalone_env,
                Duration::from_secs(900),
                &mut PortSlots::from_declarations(standalone.ports()),
            )
            .unwrap();
        let standalone_pre_plf = standalone.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        assert!(
            (standalone_pre_plf - 0.9).abs() < 1e-12,
            "standalone full-duty step must commit curve PLF 0.9, got {standalone_pre_plf}"
        );
        let standalone_blob = standalone.save_state().unwrap();
        let mut standalone_restored = ASHPHeater::new(standalone_cfg.clone());
        standalone_restored
            .init(&standalone_cfg, &standalone_env)
            .unwrap();
        standalone_restored.load_state(&standalone_blob).unwrap();
        assert_eq!(
            standalone_restored.telemetry().get(tk::PART_LOAD_FACTOR),
            Some(standalone_pre_plf),
            "restore-instant PLF must match standalone full-duty stepped PLF"
        );
        assert_eq!(
            standalone_restored.core.hvac.runtime.plf_state,
            standalone_pre_plf
        );

        let mut ideal_env = env(18.0, 8.0, 0.005);
        ideal_env.time_res = ChronoDuration::minutes(15);
        let ideal_cfg = two_stage_cfg();
        let mut ideal = ASHPHeater::new(ideal_cfg.clone());
        ideal.init(&ideal_cfg, &ideal_env).unwrap();
        ideal
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 6_000.0,
                degraded: false,
            })
            .unwrap();
        assert_eq!(ideal.update_control(&ideal_env), OperatingMode::HeatingHP);
        ideal
            .step(
                &ideal_env,
                Duration::from_secs(900),
                &mut PortSlots::from_declarations(ideal.ports()),
            )
            .unwrap();
        assert_eq!(ideal.telemetry().get(tk::PART_LOAD_FACTOR), Some(1.0));
        let ideal_blob = ideal.save_state().unwrap();
        let mut ideal_restored = ASHPHeater::new(ideal_cfg.clone());
        ideal_restored.init(&ideal_cfg, &ideal_env).unwrap();
        ideal_restored.load_state(&ideal_blob).unwrap();
        assert_eq!(
            ideal_restored.telemetry().get(tk::PART_LOAD_FACTOR),
            Some(1.0),
            "restore-instant PLF must preserve full-on ideal discrete PLF 1.0"
        );
        assert_eq!(ideal_restored.core.hvac.runtime.plf_state, 1.0);
    }

    /// `load_state` validates `plf_state` as finite and strictly positive
    /// before mutating any heater runtime or telemetry state.
    #[test]
    fn checkpoint_load_rejects_invalid_plf_state_without_mutating_heater() {
        let cfg = ashp_heater_at(0.4);
        let environment = env(18.0, -5.0, 0.005);
        let mut source = ASHPHeater::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();

        for bad_plf in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.25] {
            source.core.hvac.runtime.plf_state = bad_plf;
            let blob = source.save_state().unwrap();
            let mut restored = ASHPHeater::new(cfg.clone());
            restored.init(&cfg, &environment).unwrap();
            restored.core.hvac.runtime.plf_state = 0.875;

            let err = restored
                .load_state(&blob)
                .expect_err("non-finite or non-positive plf_state must be refused");
            assert!(
                err.to_string().contains("plf_state"),
                "rejection must name plf_state, got: {err}"
            );
            assert_eq!(
                restored.core.hvac.runtime.plf_state, 0.875,
                "failed load_state must leave existing plf_state untouched"
            );
        }
    }

    /// An ER-only checkpoint restores the same compressor-off telemetry the
    /// stepped state published, rather than reconstructing a placeholder COP
    /// and a degraded part-load factor for a compressor that did not run.
    #[test]
    fn checkpoint_restores_compressor_off_telemetry_for_er_only() {
        let cfg = heater_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(5.0);
            typed.er_setpoint_offset_c = Some(0.0);
        });
        let environment = env(18.0, 0.0, 0.003);
        let mut source = ASHPHeater::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        assert_eq!(
            source.update_control(&environment),
            OperatingMode::HeatingER
        );
        source
            .step(
                &environment,
                Duration::from_secs(60),
                &mut PortSlots::from_declarations(source.ports()),
            )
            .unwrap();
        assert_eq!(source.core_output().performance.cop, None);
        assert_eq!(source.telemetry().get(tk::PART_LOAD_FACTOR), Some(1.0));
        assert_eq!(source.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
        let state = source.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(
            restored.core_output().state.operating_mode,
            Some(OperatingMode::HeatingER)
        );
        assert_eq!(restored.core_output().performance.cop, None);
        assert_eq!(restored.telemetry().get(tk::PART_LOAD_FACTOR), Some(1.0));
        assert_eq!(restored.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
    }

    /// The checkpoint gate refuses the previous schema by name and by both
    /// versions. The previous blob persisted fraction-scaled post-DSE thermal
    /// output, so its magnitudes are not the served value this build writes;
    /// the gate, not a decode attempt, is the answer. There is no migration.
    #[test]
    fn checkpoint_gate_refuses_the_previous_version_blob_naming_both_versions() {
        let cfg = ashp_heater_at(0.4);
        let environment = env(18.0, -5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let mut blob = eq.save_state().unwrap();
        assert_eq!(
            u32::from_le_bytes(blob[..4].try_into().unwrap()),
            super::HEATER_CHECKPOINT_VERSION,
            "the saved blob carries the current schema token"
        );

        // The blob below is otherwise the valid current payload; only the
        // token claims the previous schema, so a refusal must come from the
        // gate.
        let previous = super::HEATER_CHECKPOINT_VERSION - 1;
        blob[..4].copy_from_slice(&previous.to_le_bytes());
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        let err = restored
            .load_state(&blob)
            .expect_err("a previous-version blob must be refused by the gate");
        let msg = err.to_string();
        assert!(
            msg.contains("Heater")
                && msg.contains(&format!("blob={previous}"))
                && msg.contains(&format!("expected={}", super::HEATER_CHECKPOINT_VERSION)),
            "the refusal must name the equipment and both versions; got: {msg}"
        );
        assert!(
            !msg.contains("postcard") && !msg.contains("deserialization failed"),
            "the refusal must come from the version gate, not a postcard decode; got: {msg}"
        );
    }

    /// The gate compares the token to this build's schema by inequality, not
    /// by order: a token from a schema after this one is refused by the same
    /// path, naming both versions. A checkpoint written by a newer build must
    /// never be decoded by an older one, which would read the newer payload's
    /// bytes as this schema's fields.
    #[test]
    fn checkpoint_gate_refuses_a_future_version_blob_naming_both_versions() {
        let cfg = ashp_heater_at(0.4);
        let environment = env(18.0, -5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let mut blob = eq.save_state().unwrap();
        let future = super::HEATER_CHECKPOINT_VERSION + 1;
        // The blob below is otherwise the valid current payload; only the
        // token claims the future schema, so a refusal must come from the gate.
        blob[..4].copy_from_slice(&future.to_le_bytes());
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        let err = restored
            .load_state(&blob)
            .expect_err("a blob from a future schema must be refused by the current gate");
        let msg = err.to_string();
        assert!(
            msg.contains("Heater")
                && msg.contains(&format!("blob={future}"))
                && msg.contains(&format!("expected={}", super::HEATER_CHECKPOINT_VERSION)),
            "the refusal must name the equipment and both versions; got: {msg}"
        );
        assert!(
            !msg.contains("postcard") && !msg.contains("deserialization failed"),
            "the refusal must come from the version gate, not a postcard decode; got: {msg}"
        );
    }

    /// `startup_was_on`, `startup_c_d`, `startup_time_since_start_min`, and
    /// `reset_count` must survive a checkpoint round-trip. The edge-detection
    /// flag `was_on` gates whether the next on-step fires a fresh startup
    /// ramp; losing it at checkpoint would spuriously re-trigger the ramp on
    /// restore, and losing `reset_count` diverges the diagnostic counter.
    #[test]
    fn startup_config_survives_checkpoint_heater() {
        let cfg = heater_config_with(|typed| {
            typed.common.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
            typed.hp_lockout_temp_c = Some(100.0);
            typed.er_lockout_temp_c = Some(100.0);
        });
        let environment = env(16.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        // Set startup fields directly — the test targets checkpoint
        // persistence, not the operating-mode path that sets these fields.
        eq.core.hvac.runtime.startup.c_d = 0.25;
        eq.core.hvac.runtime.startup.time_since_start_min = 2.5;
        eq.core.hvac.runtime.startup.was_on = true;
        eq.core.hvac.runtime.startup.reset_count = 4;

        let saved_c_d = eq.core.hvac.runtime.startup.c_d;
        let saved_timer = eq.core.hvac.runtime.startup.time_since_start_min;

        let state = eq.save_state().unwrap();

        let mut restored = ASHPHeater::new(cfg.clone());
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

    /// Companion to the AC-side step-level regression test: `ASHPHeater::step`
    /// reaches the startup-ramp bookkeeping unconditionally on every timestep
    /// (compute_step has no operating-mode gate), so a real off-step records
    /// `was_on = false` and a genuine restart fires a fresh ramp. Locks the
    /// unconditional-call contract at the `step()` dispatch level — the seam
    /// where the AC-side bug lived — rather than at `capacity_multiplier`
    /// level. OCHRE updates the equivalent previous-mode state unconditionally
    /// every timestep (HVAC.py:616).
    #[test]
    fn heater_step_off_step_clears_was_on_and_restart_fires_fresh_ramp() {
        let cfg = heater_config_with(|typed| {
            typed.common.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        });
        // Cold zone (16 °C < 21 °C heating setpoint) → HP on. OAT 5 °C is
        // above DEFAULT_HP_LOCKOUT_TEMP_C (-17.78 °C) and above
        // DEFAULT_ER_LOCKOUT_TEMP_C (4.44 °C), so the mode is pure HeatingHP.
        let cold = env(16.0, 5.0, 0.003);
        // Deadband zone (21 °C < 24 °C < 26 °C cooling setpoint) → Off.
        let warm = env(24.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &cold).unwrap();
        // Startup ramp is opt-in (DEFAULT_STARTUP_CD = 0.0); enable it the
        // same way startup_config_survives_checkpoint_heater does.
        eq.core.hvac.runtime.startup.c_d = 0.25;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // dt = 60 s → dt_min = 1.0, so a fresh ramp evaluates at t = 0.5 min.
        let dt = Duration::from_secs(60);

        // On-step: ramp starts.
        eq.update_control(&cold);
        eq.step(&cold, dt, &mut ports).unwrap();
        assert!(
            eq.core.hvac.runtime.startup.was_on,
            "was_on must be true after HP on-step"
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

        // Off-step: was_on must flip false, timer preserved.
        eq.update_control(&warm);
        eq.step(&warm, dt, &mut ports).unwrap();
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

        // Restart step: fresh ramp, not continued decay.
        eq.update_control(&cold);
        eq.step(&cold, dt, &mut ports).unwrap();
        let restart_timer = eq.core.hvac.runtime.startup.time_since_start_min;
        assert!(
            (restart_timer - 0.5).abs() < 1e-12,
            "restart must fire a fresh ramp (timer reset, then advanced to \
             0.5·dt = 0.5 min), not continue the old ramp to 1.5 min; got {restart_timer}"
        );
        assert_eq!(
            eq.core.hvac.runtime.startup.reset_count, 2,
            "restart must count a second timer reset"
        );
    }

    // ---------------------------------------------------------------------------
    // Integration test: default curves vs identity curves produce measurable
    // energy difference.
    //
    // The ticket DoD requires: "Annual heating energy in a cold-climate
    // simulation differs by >15% from identity-curve baseline." A full annual
    // BESTEST run is impractical in a unit test; instead we run a synthetic
    // 24-hour cold day and verify the biquadratic correction propagates through
    // the full init → step → port accumulation path to produce a significant
    // thermal output difference.
    //
    // This test exercises the complete hot path:
    //   init → maybe_substitute_defaults → compute_step → cap_ratio used in
    //   steady_capacity_w = stage_capacity_w * cap_ratio → hp_capacity_w →
    //   write_zone_thermal_contributions → port sensible_gain_w.
    //
    // A bug that silently discards the biquadratic correction (e.g. an
    // accidental `let (_, _cap_ratio)` with an ignored value) would cause
    // this test to fail because the two heaters would produce identical output.
    // ---------------------------------------------------------------------------

    #[test]
    fn ashp_default_curves_reduce_thermal_output_vs_identity_at_cold_oat() {
        let mut cfg_default = heater_config_with(|_| {});
        cfg_default.test_extras_mut().remove("biquadratic_coeffs");

        let mut cfg_identity = heater_config_with(|_| {});
        add_identity_biquadratic_curves(&mut cfg_identity);

        let mut eq_default = ASHPHeater::new(cfg_default.clone());
        let mut eq_identity = ASHPHeater::new(cfg_identity.clone());

        let cold_env = env(18.0, -8.3, 0.002);

        eq_default.init(&cfg_default, &cold_env).unwrap();
        eq_identity.init(&cfg_identity, &cold_env).unwrap();

        eq_default.update_control(&cold_env);
        eq_identity.update_control(&cold_env);

        let n_steps = 1440_usize;
        let dt = Duration::from_secs(60);

        let mut total_thermal_default_w_s: f64 = 0.0;
        let mut total_thermal_identity_w_s: f64 = 0.0;

        for _ in 0..n_steps {
            let mut ports_default = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let mut ports_identity = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };

            eq_default.step(&cold_env, dt, &mut ports_default).unwrap();
            eq_identity
                .step(&cold_env, dt, &mut ports_identity)
                .unwrap();

            total_thermal_default_w_s +=
                ports_default.thermal[0].sensible_gain_w * dt.as_secs_f64();
            total_thermal_identity_w_s +=
                ports_identity.thermal[0].sensible_gain_w * dt.as_secs_f64();

            ports_default.thermal[0].zero();
            ports_identity.thermal[0].zero();
        }

        let ratio = total_thermal_default_w_s / total_thermal_identity_w_s;
        assert!(
            ratio < 0.85,
            "Default curves must reduce thermal output by >15% vs identity at OAT=-8.3°C; \
             got ratio={ratio:.4} (default={total_thermal_default_w_s:.0} W·s, \
             identity={total_thermal_identity_w_s:.0} W·s)"
        );

        let cap_ratio_default = eq_default.telemetry().get(tk::CAP_RATIO).unwrap_or(1.0);
        assert!(
            cap_ratio_default < 0.8,
            "CAP_RATIO telemetry with default curves must be < 0.8 at -8.3°C; \
             got {cap_ratio_default:.6}"
        );

        let cap_ratio_identity = eq_identity.telemetry().get(tk::CAP_RATIO).unwrap_or(1.0);
        assert!(
            (cap_ratio_identity - 1.0).abs() < 0.01,
            "CAP_RATIO telemetry with identity curves must be ≈ 1.0; \
             got {cap_ratio_identity:.6}"
        );
    }

    mod capacity_retention_tests;

    mod resolved_parameter_tests;

    // -----------------------------------------------------------------------
    // Charge defect ratio — physics-level regression test for HP heater
    // -----------------------------------------------------------------------

    fn hp_charge_defect_config(charge_defect_ratio: Option<f64>) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "HP Heater".to_string(),
            "ASHP Heater".to_string(),
            HeatPumpHeaterConfig {
                reject_unknown_keys: crate::RejectUnknownKeys,
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    charge_defect_ratio,
                    equipment_id: None,
                    zone_id: Some(1),
                    heating_capacity_w: Some(8_000.0),
                    heating_eir: Some(0.33),
                    stage_heating_capacities_w: None,
                    stage_heating_eirs: None,
                    backup_fuel: None,
                    backup_capacity_w: Some(4_000.0),
                    backup_eir: None,
                    fraction_heating_load_served: None,
                    cooling_capacity_w: None,
                    cooling_eir: None,
                    stage_cooling_capacities_w: None,
                    stage_cooling_eirs: None,
                    fraction_cooling_load_served: None,
                    number_of_speeds: 1,
                    is_mini_split: false,
                    shr: None,
                    fan_power_w: None,
                    fan_power_w_per_cfm: None,
                    airflow_m3_s_per_w: None,
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    hysteresis_c: Some(1.0),
                    duct: Default::default(),
                    biquadratic_x1_min: None,
                    biquadratic_x1_max: None,
                    biquadratic_x2_min: None,
                    biquadratic_x2_max: None,
                    ff_min: None,
                    ff_max: None,
                    plf_min: None,
                    plf_max: None,
                    min_compressor_fraction: None,
                    eir_part_load_benefit: None,
                    er_stages: 1,
                    ..Default::default()
                },
                hp_lockout_temp_c: None,
                er_lockout_temp_c: None,
                max_oat_supplemental_c: None,
                er_setpoint_offset_c: None,
                er_hard_lockout_time_s: None,
                er_soft_lockout_time_s: None,
                heating_shr: None,
                capacity_ratio_at_17f: None,
                heating_capacity_retention_fraction: None,
                heating_capacity_retention_temp_c: None,
                defrost: DefrostConfig::default(),
                crankcase_capacity_curve_coeffs: None,
                crankcase_heater_threshold_c: None,
                crankcase_heater_w: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn charge_defect_reduces_rated_heating_capacity_and_raises_eir() {
        // r = -0.10 (10% undercharge):
        //   capacity × (1 + 0.9 × (−0.10)) = × 0.91 — heating output falls 9 %
        //   EIR     × (1 + (−0.9) × (−0.10)) = × 1.09 — efficiency degrades 9 %
        // An undercharged heat pump compressor moves less refrigerant and works
        // harder per unit of heating, so COP falls (EIR rises).
        let cfg = hp_charge_defect_config(Some(-0.10));
        let mut hp = ASHPHeater::new(cfg.clone());
        let e = env(18.0, 8.0, 0.004);
        hp.init(&cfg, &e).unwrap();

        let capacity = hp.core.hvac.config.heating_capacities_w[0];
        let expected_cap = 8_000.0 * 0.91;
        assert!(
            (capacity - expected_cap).abs() / expected_cap < 1e-3,
            "charge_defect_ratio=-0.10 must reduce heating capacity by 9%; expected {expected_cap} got {capacity}"
        );

        let eir = hp.core.hvac.config.eir_by_stage[0];
        let expected_eir = 0.33 * 1.09;
        assert!(
            (eir - expected_eir).abs() / expected_eir < 1e-3,
            "charge_defect_ratio=-0.10 must raise heating EIR by 9% (efficiency degrades); expected {expected_eir} got {eir}"
        );
    }

    // -----------------------------------------------------------------------
    // GSHP regression tests — verify init() preserves constructor defaults
    // (lockout temps, defrost) against the ASHP default overwrite bug.
    // -----------------------------------------------------------------------

    fn gshp_typed_config() -> HeatPumpHeaterConfig {
        let mut cfg = heater_typed_config();
        cfg.common.heating_capacity_w = Some(10_000.0);
        cfg.common.heating_eir = Some(0.25);
        cfg.common.backup_capacity_w = Some(0.0);
        cfg
    }

    #[test]
    fn gshp_init_preserves_infinite_lockout_and_disabled_defrost() {
        let typed = gshp_typed_config();
        let cfg = EquipmentConfig::from_typed(
            "gshp_heater".to_string(),
            "GSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = GshpHeater::new(cfg.clone());
        let e = env(18.0, -5.0, 0.002);
        eq.init(&cfg, &e).unwrap();

        assert_eq!(eq.core.hp_lockout_temp_c, -100.0);
        assert_eq!(eq.core.er_lockout_temp_c, 100.0);
        assert_eq!(eq.core.max_oat_supplemental_c, f64::INFINITY);
        assert_eq!(eq.core.hp_lockout_hysteresis_c, 0.0);
        assert_eq!(eq.core.defrost_config.control, DefrostControl::Disabled);
    }

    #[test]
    fn gshp_not_locked_out_at_cold_ambient() {
        let typed = gshp_typed_config();
        let cfg =
            EquipmentConfig::from_typed("gshp_cold".to_string(), "GSHP Heater".to_string(), typed)
                .unwrap();
        let mut eq = GshpHeater::new(cfg.clone());
        let e = env(18.0, -30.0, 0.001);
        eq.init(&cfg, &e).unwrap();
        assert!(eq.core.hp_available);
    }

    #[test]
    fn gshp_defrost_never_active_regardless_of_ambient() {
        let typed = gshp_typed_config();
        let cfg = EquipmentConfig::from_typed(
            "gshp_defrost".to_string(),
            "GSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = GshpHeater::new(cfg.clone());
        let e = env(18.0, -5.0, 0.006);
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 8_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&e);
        eq.step(
            &e,
            Duration::from_secs(900),
            &mut PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            },
        )
        .unwrap();
        assert_eq!(eq.core.defrost_config.control, DefrostControl::Disabled);
        assert!(!eq.core.defrost_active);
    }

    /// Borehole parameters wired through `HeatPumpCommonConfig` must reach
    /// `BoreholeGFunctionModel` and influence `compute_entering_water_temp`.
    /// Deeper boreholes (120 m vs default 60 m) halve the per-unit-length
    /// heat extraction rate, yielding a higher entering water temperature in
    /// heating mode. This test covers the full wiring chain:
    /// `HeatPumpCommonConfig` → `init_from_typed` → `BoreholeConfig` →
    /// `BoreholeGFunctionModel`.
    #[test]
    fn gshp_heater_borehole_depth_reaches_ewt() {
        let e = env(18.0, -5.0, 0.002);

        // Default borehole depth (60 m from BoreholeConfig::default()).
        let typed_default = gshp_typed_config();
        let cfg_default = EquipmentConfig::from_typed(
            "gshp_default".to_string(),
            "GSHP Heater".to_string(),
            typed_default,
        )
        .unwrap();
        let mut eq_default = GshpHeater::new(cfg_default.clone());
        eq_default.init(&cfg_default, &e).unwrap();

        // Custom borehole depth (120 m).
        let mut typed_deep = gshp_typed_config();
        typed_deep.common.borehole_depth_m = Some(120.0);
        let cfg_deep = EquipmentConfig::from_typed(
            "gshp_deep".to_string(),
            "GSHP Heater".to_string(),
            typed_deep,
        )
        .unwrap();
        let mut eq_deep = GshpHeater::new(cfg_deep.clone());
        eq_deep.init(&cfg_deep, &e).unwrap();

        // Record identical heat extraction (5 kW for 1 h) in both models.
        // Heating mode extracts heat FROM the ground: negative Q per Eskilson.
        let heat_rate_w = -5_000.0;
        let dt_s = 3600.0;
        eq_default
            .core
            .source_temp
            .record_source_heat_rate(heat_rate_w, dt_s);
        eq_deep
            .core
            .source_temp
            .record_source_heat_rate(heat_rate_w, dt_s);

        // q_per_unit = Q / H / N — deeper borehole has half the per-unit-
        // length heat rate, so the resistive temperature drop is smaller and
        // the entering water temperature is higher.
        let ewt_default = eq_default.core.source_temp.compute(&e);
        let ewt_deep = eq_deep.core.source_temp.compute(&e);
        assert!(
            ewt_deep > ewt_default,
            "deeper borehole (120 m) should yield higher entering water temperature \
             in heating mode than default (60 m); got deep={ewt_deep:.3}, default={ewt_default:.3}"
        );
    }

    /// A heating call serving no space records no ground load. The ground
    /// temperature is the observable side effect here: reconstructing a
    /// borehole rate from zeroed telemetry would not detect a gross write.
    #[test]
    fn gshp_heater_zero_fraction_leaves_ground_temperature_undisturbed() {
        let cfg = gshp_heater_at(0.0);
        let environment = env(18.0, -5.0, 0.002);
        let mut eq = GshpHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        let far_field = eq.core.source_temp.compute(&environment);

        assert_eq!(eq.update_control(&environment), OperatingMode::Standby);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();

        assert_eq!(
            eq.core.source_temp.compute(&environment),
            far_field,
            "a zero-fraction heating call must not perturb the ground model"
        );
    }

    /// Real GSHP heating wiring: stepping a production-constructed
    /// `GshpHeater` under a heating call must route the step's heat
    /// extraction through `SourceTemperature::BoreholeGFunction` so that
    /// subsequent entering water temperatures fall, and stay finite, across
    /// enough steps to exercise `AggregatedLoadHistory` coalescing.
    #[test]
    fn gshp_heater_step_records_extraction_that_cools_entering_water() {
        let mut typed = gshp_typed_config();
        // The borehole extraction is the served coil load: the served
        // capacity minus the served compressor draw.
        typed.common.fraction_heating_load_served = Some(0.5);
        // Four boreholes keep the per-borehole extraction rate moderate, so
        // the unit keeps running across all steps instead of collapsing its
        // output against an oversized single-borehole temperature swing.
        typed.common.number_of_boreholes = Some(4);
        let cfg = EquipmentConfig::from_typed(
            "gshp_wiring".to_string(),
            "GSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let e = env(18.0, -5.0, 0.002);
        let mut eq = GshpHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        assert_eq!(eq.core.hvac.config.space_fraction, 0.5);
        let reference = hares_physics::borehole::BoreholeGFunctionModel::new(
            hares_physics::borehole::BoreholeConfig {
                number_of_boreholes: 4,
                ..Default::default()
            },
        );

        // With no recorded history the entering water temperature is the
        // undisturbed far-field ground temperature.
        let ewt_baseline = eq.core.source_temp.compute(&e);
        assert!(ewt_baseline.is_finite());

        eq.update_control(&e);
        assert_eq!(eq.core.operating_mode, OperatingMode::HeatingHP);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // More steps than the history's MAX_BLOCKS_PER_LEVEL (8), so the
        // recorded load is exercised through block coalescing, not just the
        // verbatim level-0 blocks.
        for step_number in 1..=10 {
            eq.step(&e, Duration::from_secs(900), &mut ports).unwrap();
            assert!(
                eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0) > 0.0,
                "GSHP heater must deliver heat on step {step_number}; without a \
                 heating call the borehole would never see a load"
            );
            let ewt = eq.core.source_temp.compute(&e);
            let tel = eq.telemetry();
            let expected_heat_w = -(tel.get(tk::HP_CAPACITY_W).unwrap_or(0.0)
                - tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0));
            reference.record_heat_rate(expected_heat_w, 900.0);
            let expected_ewt = reference.compute_entering_water_temp(&e);
            assert!(
                (ewt - expected_ewt).abs() < 1e-9,
                "step {step_number} must record only heat-pump coil extraction: got \
                 {ewt:.12} degrees C, energy-balance reference {expected_ewt:.12}"
            );
            assert!(
                ewt.is_finite(),
                "entering water temperature must stay finite after step {step_number}"
            );
            assert!(
                ewt < ewt_baseline,
                "entering water temperature must sit below the undisturbed far-field \
                 baseline ({ewt_baseline:.3} degrees C) after step {step_number} records heat \
                 extraction; got {ewt:.3}"
            );
            // A ground loop circulates (possibly glycol-treated) water: below
            // about -40 C it freezes and above 100 C it boils, so a heat rate
            // grossly overstated against the model's own load pushes the
            // computed entering water temperature past one of these bounds.
            assert!(
                (-40.0..=100.0).contains(&ewt),
                "entering water temperature {ewt:.3} degrees C after step {step_number} is outside \
                 the physical range of a ground-loop fluid"
            );
        }
    }

    /// Backup resistance heat is delivered indoors and must not add to the
    /// ground-loop extraction recorded during combined heat-pump operation.
    #[test]
    fn gshp_heater_combined_mode_excludes_backup_heat_from_ground_extraction() {
        let mut typed = gshp_typed_config();
        typed.common.backup_capacity_w = Some(4_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.number_of_boreholes = Some(4);
        let cfg = EquipmentConfig::from_typed(
            "gshp_combined".to_string(),
            "GSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let e = env(18.0, -5.0, 0.002);
        let mut eq = GshpHeater::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 20_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(900), &mut ports).unwrap();

        let tel = eq.telemetry();
        let hp_capacity_w = tel.get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let compressor_w = tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0);
        assert!(hp_capacity_w > 0.0 && compressor_w > 0.0);
        assert!(
            tel.get(tk::ER_CAPACITY_W).unwrap_or(0.0) > 0.0,
            "the combined-mode fixture must actually run backup resistance heat"
        );

        let reference = hares_physics::borehole::BoreholeGFunctionModel::new(
            hares_physics::borehole::BoreholeConfig {
                number_of_boreholes: 4,
                ..Default::default()
            },
        );
        reference.record_heat_rate(-(hp_capacity_w - compressor_w), 900.0);
        let expected_ewt = reference.compute_entering_water_temp(&e);
        let actual_ewt = eq.core.source_temp.compute(&e);
        assert!(
            (actual_ewt - expected_ewt).abs() < 1e-9,
            "backup heat must not change ground extraction: actual {actual_ewt:.12} \
             degrees C, heat-pump-only reference {expected_ewt:.12}"
        );
    }

    /// Direct 60 s GSHP and WSHP heating wrappers route to ideal capacity
    /// without a thermostat override: each publishes the ideal target, delivers
    /// the solver's request, and keeps its source-temperature model (cooling
    /// borehole entering water for GSHP, constant loop temperature for WSHP).
    #[test]
    fn gshp_and_wshp_heating_wrappers_deliver_requests_at_fine_timestep() {
        const REQUEST_W: f64 = 5_000.0;
        macro_rules! check {
            ($class:literal, $constructor:expr, $is_borehole:expr) => {{
                let mut typed = heater_typed_config();
                typed.common.heating_capacity_w = Some(8_000.0);
                typed.common.heating_eir = Some(0.33);
                typed.common.backup_capacity_w = Some(0.0);
                typed.common.fan_power_w = Some(0.0);
                typed.common.setpoint.heating_setpoint_c = Some(21.0);
                typed.common.hysteresis_c = Some(1.0);
                let mut cfg = EquipmentConfig::from_typed(
                    $class.to_string(),
                    $class.to_string(),
                    typed,
                )
                .unwrap();
                add_identity_biquadratic_curves(&mut cfg);
                let env = env(18.0, 8.0, 0.003);
                assert_eq!(
                    env.time_res,
                    ChronoDuration::seconds(60),
                    "fixture must run at a 60 s timestep"
                );
                let mut eq = $constructor(cfg.clone());
                eq.init(&cfg, &env).unwrap();
                assert!(
                    !eq.core.hvac.thermostat_fsm.thermostat.use_ideal_capacity,
                    "{}: the 60 s routing must not need a thermostat override",
                    $class
                );
                eq.prepare_control(&env);
                assert_eq!(
                    eq.ideal_target(),
                    Some((ZoneId(1), 21.0)),
                    "{}: a 60 s heating call must expose the solver target",
                    $class
                );
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: REQUEST_W,
                    degraded: false,
                })
                .unwrap();
                assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
                let source_before = eq.core.source_temp.compute(&env);
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&env, Duration::from_secs(60), &mut ports)
                    .unwrap();
                let source_after = eq.core.source_temp.compute(&env);
                let zone1 = ports
                    .thermal
                    .iter()
                    .find(|item| item.zone == ZoneId(1))
                    .expect("served zone thermal port must exist");
                assert!(
                    (zone1.sensible_gain_w - REQUEST_W).abs() < 1e-6,
                    "{}: served sensible delivery must close on {} W, got {} W",
                    $class,
                    REQUEST_W,
                    zone1.sensible_gain_w
                );
                assert!(
                    source_after.is_finite(),
                    "{}: source temperature must stay finite",
                    $class
                );
                if $is_borehole {
                    assert!(
                        source_after < source_before,
                        "{}: heating extraction must cool the borehole entering water from {} to {}",
                        $class,
                        source_before,
                        source_after
                    );
                } else {
                    assert!(
                        (source_after - source_before).abs() < 1e-12,
                        "{}: the WSHP source is a constant loop temperature, got {} -> {}",
                        $class,
                        source_before,
                        source_after
                    );
                }
            }};
        }
        check!("GSHP Heater", GshpHeater::new, true);
        check!("WSHP Heater", WshpHeater::new, false);
    }

    /// Verify that CAP_RATIO_RAW captures the negative pre-clamp biquadratic
    /// value in cold-climate simulation while CAP_RATIO stays at 0.0 (clamped).
    ///
    /// At −35°C outdoor with MSHP variable-speed heating capacity coefficients
    /// the unclamped curve evaluates to approximately −0.124 (at 21.1°C indoor)
    /// and −0.103 (at 19°C indoor). The output_min=0.0 clamp forces
    /// CAP_RATIO=0.0, while CAP_RATIO_RAW preserves the unclamped value.
    /// This exercises the full init → compute_step → telemetry.set() path.
    #[test]
    fn cap_ratio_raw_captures_negative_pre_clamp_value_in_cold_climate() {
        let mut cfg = heater_config_with(|_| {});
        // MSHP variable-speed heating capacity curve coefficients from OCHRE
        // `MSHP Heater.csv` column `Variable_1`, rows a_cap_t to f_cap_t and a_eir_t to f_eir_t.
        // Capacity curve: 1.002928121 − 0.010386676·T_indoor + 0.025961538·T_outdoor.
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1.002928121,-0.010386676,0,0.025961538,0,0],\
              [0.966475473,0.00591495,0.000191202,-0.012965668,0.00004225,-0.000524003]]"
                .into(),
        );

        let mut eq = ASHPHeater::new(cfg.clone());
        // Zone at 19°C (below 21°C setpoint) so thermostat enters heating;
        // outdoor −35°C forces the biquadratic into negative territory.
        let cold_env = env(19.0, -35.0, 0.002);
        eq.init(&cfg, &cold_env).unwrap();
        eq.update_control(&cold_env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&cold_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        let cap_ratio = eq.telemetry().get(tk::CAP_RATIO).unwrap();
        assert!(
            cap_ratio >= 0.0,
            "CAP_RATIO must be >= 0.0 with output_min=0.0 clamp at −35°C outdoor; got {cap_ratio}"
        );

        let cap_ratio_raw = eq.telemetry().get(tk::CAP_RATIO_RAW).unwrap();
        assert!(
            cap_ratio_raw < 0.0,
            "CAP_RATIO_RAW must capture negative pre-clamp biquadratic value at −35°C outdoor; \
             got {cap_ratio_raw}"
        );
    }

    /// Reference pin: a 12 kW, HSPF 9.5 ASHP on the DEFAULT curves, stepping at
    /// −17 °C outdoor just above its −17.8 °C lockout, delivers the
    /// reference's capacity and COP ratios.
    ///
    /// OS-HPXML v1.12.0's RESNET Addendum 82 anchor model
    /// (`HPXMLtoOpenStudio/resources/defaults.rb:8254` qm17full = 0.626,
    /// `:8287` eirm17full = 1.356, linear below): capacity ratio at -17 C
    /// is 0.43152 and the normalized COP (1/EIR ratio) is 0.560211. Evaluated
    /// conservatively against OCHRE's legacy seasonal reference point
    /// (9.5 / 3.412141633 = 2.784), that gives a legacy reference-normalized
    /// full-load COP of 2.784 * 0.560211 ~= 1.56 (>= 1.0); production
    /// single-speed HPXML resolution now uses the 47 F gross rated COP
    /// regression (~4.445 at HSPF 9.5, giving ~2.49 at -17 C). The previous
    /// OCHRE CSV defaults read capacity 0.485 and EIR 1.545 at -17 C
    /// (legacy reference-normalized COP 1.80, 16% optimistic).
    #[test]
    fn ashp_default_curves_match_reference_at_minus_17c() {
        let mut cfg = heater_config_with(|typed| {
            typed.common.heating_capacity_w = Some(12_000.0);
            // Explicit legacy seasonal reference EIR so the curve check pins
            // the conservative D-014 reference-normalized lower bound.
            typed.common.heating_eir = Some(3.412_141_633 / 9.5);
        });
        // Drop the harness's injected identity curves so the equipment-type
        // default substitution runs.
        cfg.test_extras_mut().remove("biquadratic_coeffs");
        // Dry January air (RH ~80% at −17 °C): the on-demand defrost model's
        // frost delta-w stays near its floor, matching the ledger's scenario.
        let cold_env = env(19.0, -17.0, 0.001);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &cold_env).unwrap();
        eq.update_control(&cold_env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&cold_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        // The curve outputs as the live step observed them.
        let cap_ratio = eq.telemetry().get(tk::CAP_RATIO).unwrap();
        assert!(
            (cap_ratio - 0.431_52).abs() < 1e-3,
            "CAP_RATIO at −17 °C must match the reference's linear \
             extrapolation of qm17full (0.626 at 17 °F): expected ≈ 0.43152, \
             got {cap_ratio:.6}"
        );

        let eir_ratio = eq.telemetry().get(tk::EIR_RATIO).unwrap();
        assert!(
            (eir_ratio - 1.785_449).abs() < 1e-3,
            "EIR_RATIO at −17 °C must match the reference's extrapolated \
             power/capacity lines: expected ≈ 1.785449, got {eir_ratio:.6}"
        );

        // The normalized COP (1/EIR ratio) pins the -17 C curve output;
        // evaluated against OCHRE's legacy seasonal reference point
        // (9.5 / 3.412141633), the conservative reference-normalized COP is
        // ~1.56 (production 47 F rated COP at HSPF 9.5 gives ~2.49).
        let cop_ratio = 1.0 / eir_ratio;
        assert!(
            (cop_ratio - 0.560_211).abs() < 1e-3,
            "the normalized COP at -17 C must match the reference \
             (0.560211), got {cop_ratio:.6}"
        );
        let cop_legacy_ref = (9.5 / 3.412_141_633) * cop_ratio;
        assert!(
            cop_legacy_ref >= 1.0,
            "the legacy reference-normalized full-load COP at -17 C must stay \
             at or above 1.0 for an HSPF 9.5 unit; got {cop_legacy_ref:.4}"
        );
    }

    // -----------------------------------------------------------------------
    // The wrapper newtypes must forward reset_stochastic_state
    //
    // The core's Equipment impl rewinds the thermostat's schedule setpoint
    // sources (the warm-up boundary's call: the dwelling loops
    // `reset_stochastic_state` over its equipment). A wrapper newtype that
    // kept the trait's no-op default leaked the warm-up's draws into
    // production day 1: the inner core's stochastic setpoint sources never
    // rewound.
    // -----------------------------------------------------------------------

    use hares_types::{DayFilter, DistributionKind, ScheduleSourceState, TimeWindow};

    use crate::EquipmentRegistry;

    /// A seeded noisy TimeWindows heating setpoint source: an all-day
    /// window with Gaussian noise, so every step's read draws from the
    /// source's rng and the stream's position shows in the resolved
    /// setpoint.
    fn noisy_setpoint_heater_config() -> HeatPumpHeaterConfig {
        let mut typed = heater_typed_config();
        typed.common.setpoint.heating_setpoint_source = Some(ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                21.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 0.5,
                },
                None,
                None,
            )],
            default: Some(21.0),
            seed: Some([7u8; 32]),
        });
        typed
    }

    /// The 900 s production step convention, the clock advanced `step`
    /// steps past the base instant.
    fn step_env_at(step: usize) -> EnvironmentState {
        let mut e = make_env(18.0, 5.0, 0);
        e.current_time += ChronoDuration::seconds(900 * step as i64);
        e.time_res = ChronoDuration::seconds(900);
        e
    }

    /// One control-plus-step cycle at the step's own instant: the
    /// thermostat's source read (and its noisy draw) happens in
    /// `update_control`, the telemetry lands in `step`.
    fn drive_step(eq: &mut dyn Equipment, step: usize) {
        let e = step_env_at(step);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&e);
        eq.step(&e, Duration::from_secs(900), &mut ports)
            .expect("the step runs");
    }

    fn noisy_source_state(core: &super::HeatPumpHeaterCore) -> hares_types::ScheduleSourceState {
        core.hvac
            .thermostat_fsm
            .heating_setpoint_source
            .as_ref()
            .expect("the noisy heating setpoint source is configured")
            .capture_state()
    }

    #[test]
    fn heat_pump_heater_classes_forward_duct_step_context_to_their_hvac_core() {
        let ctx = hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.025,
            mechanical_supply_m3_s: 0.035,
            mechanical_exhaust_m3_s: 0.035,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        };
        let fresh = hares_physics::duct_model::DuctStepContext::default();

        let mut ashp = ASHPHeater::new(ashp_heater_at(1.0));
        assert_eq!(ashp.core.hvac.duct_step_context, fresh);
        ashp.set_duct_step_context(ctx);
        assert_eq!(ashp.core.hvac.duct_step_context, ctx);

        let mut mshp = MinisplitHeater::new(mshp_heater_at(1.0));
        assert_eq!(mshp.core.hvac.duct_step_context, fresh);
        mshp.set_duct_step_context(ctx);
        assert_eq!(mshp.core.hvac.duct_step_context, ctx);

        let mut gshp = GshpHeater::new(gshp_heater_at(1.0));
        assert_eq!(gshp.core.hvac.duct_step_context, fresh);
        gshp.set_duct_step_context(ctx);
        assert_eq!(gshp.core.hvac.duct_step_context, ctx);

        let mut wshp = WshpHeater::new(wshp_heater_at(1.0));
        assert_eq!(wshp.core.hvac.duct_step_context, fresh);
        wshp.set_duct_step_context(ctx);
        assert_eq!(wshp.core.hvac.duct_step_context, ctx);
    }

    /// Every wrapper newtype must forward `reset_stochastic_state` to its
    /// core: after ten draws, the trait call through the wrapper must
    /// rewind the thermostat's noisy setpoint source to its construction
    /// position (the draw counter at zero, the generator at its seed). A
    /// wrapper that silently keeps the trait's no-op default fails this,
    /// and a future registry-built heater can regress the same way.
    #[test]
    fn the_wrapper_newtypes_forward_reset_stochastic_state_to_their_core() {
        macro_rules! forwarding_case {
            ($class:literal, $ctor:expr) => {{
                let cfg = EquipmentConfig::from_typed(
                    "hp1".to_string(),
                    $class.to_string(),
                    noisy_setpoint_heater_config(),
                )
                .expect("typed config");
                let mut w = $ctor(cfg.clone());
                w.init(&cfg, &step_env_at(0)).expect("init");
                for step in 0..10 {
                    drive_step(&mut w, step);
                }
                let advanced = match noisy_source_state(&w.core) {
                    ScheduleSourceState::NoisyTimeWindows {
                        draw_count,
                        rng_word_pos,
                    } => (draw_count, rng_word_pos),
                    other => panic!("expected the noisy TimeWindows state, got {other:?}"),
                };
                assert_eq!(
                    advanced.0, 10,
                    "ten warm-up reads must draw ten times for this pin to mean anything"
                );
                w.reset_stochastic_state();
                let rewound = noisy_source_state(&w.core);
                (advanced, rewound)
            }};
        }

        let cases = [
            (
                "ASHP Heater",
                forwarding_case!("ASHP Heater", ASHPHeater::new),
            ),
            (
                "MSHP Heater",
                forwarding_case!("MSHP Heater", MinisplitHeater::new),
            ),
            (
                "GSHP Heater",
                forwarding_case!("GSHP Heater", GshpHeater::new),
            ),
            (
                "WSHP Heater",
                forwarding_case!("WSHP Heater", WshpHeater::new),
            ),
        ];
        for (class, (advanced, rewound)) in cases {
            assert_ne!(
                advanced.1, 0,
                "{class}: the warm-up's draws must move the generator for this pin to mean anything"
            );
            assert_eq!(
                rewound,
                ScheduleSourceState::NoisyTimeWindows {
                    draw_count: 0,
                    rng_word_pos: 0
                },
                "{class}: the wrapper must forward reset_stochastic_state so the \
                 thermostat's noisy setpoint source rewinds to its construction position",
            );
        }
    }

    /// Every wrapper newtype must forward `prepare_control` to its core. A
    /// wrapper that silently kept the trait's default (which delegates to
    /// `update_control`) would commit the whole control transition in Step 1c.
    #[test]
    fn the_wrapper_newtypes_forward_prepare_control_to_their_core() {
        macro_rules! forwarding_case {
            ($class:literal, $ctor:expr) => {{
                let cfg = EquipmentConfig::from_typed(
                    "hp1".to_string(),
                    $class.to_string(),
                    noisy_setpoint_heater_config(),
                )
                .expect("typed config");
                let mut w = $ctor(cfg.clone());
                w.init(&cfg, &step_env_at(0)).expect("init");

                // A shared source advances its cursor on every read, so the
                // cursor proves the wrapper reached the core's preparation.
                w.core.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
                    data: std::sync::Arc::from(vec![21.0, 21.5]),
                    cursor: 0,
                    boundary: BoundaryPolicy::Clamp,
                });
                w.prepare_control(&step_env_at(0));
                assert_eq!(
                    shared_source_cursor(&w.core.hvac.thermostat_fsm.heating_setpoint_source),
                    1,
                    "{}: the wrapper must forward prepare_control to its core",
                    $class,
                );
                // The forwarding target is the non-committing preparation, not
                // the trait's default delegating to `update_control`: the zone
                // is below setpoint, yet no control transition was committed.
                assert_eq!(
                    w.core.operating_mode,
                    OperatingMode::Off,
                    "{}: prepare_control must not commit a control transition",
                    $class,
                );
            }};
        }

        forwarding_case!("ASHP Heater", ASHPHeater::new);
        forwarding_case!("MSHP Heater", MinisplitHeater::new);
        forwarding_case!("GSHP Heater", GshpHeater::new);
        forwarding_case!("WSHP Heater", WshpHeater::new);
    }

    /// The warm-up boundary's neutrality on a registry-built heater: after
    /// the boundary's reset, day 1's resolved setpoints and delivered
    /// power must be bit-identical whatever the warm-up drew. The no-op
    /// default leaked the warm-up's draws into day 1: a longer warm-up
    /// left the noisy source's generator further along, and day 1's
    /// draws moved with it.
    #[test]
    fn warmup_length_never_reaches_a_registry_built_heaters_first_day() {
        let run = |warmup_steps: usize| -> Vec<u64> {
            let registry = EquipmentRegistry::new();
            let cfg = EquipmentConfig::from_typed(
                "ashp1".to_string(),
                "ASHP Heater".to_string(),
                noisy_setpoint_heater_config(),
            )
            .expect("typed config");
            let mut eq = registry.create("ASHP Heater", cfg.clone()).expect("create");
            eq.init(&cfg, &step_env_at(0)).expect("init");
            for step in 0..warmup_steps {
                drive_step(eq.as_mut(), step);
            }
            eq.reset_stochastic_state();
            let mut bits = Vec::new();
            for production in 0..96 {
                let step = warmup_steps + production;
                drive_step(eq.as_mut(), step);
                let telemetry = eq.telemetry();
                for key in [
                    tk::SCHEDULE_HEATING_SETPOINT_C,
                    tk::HEATING_SETPOINT_C,
                    tk::ELECTRIC_KW,
                    tk::THERMAL_OUTPUT_W,
                    tk::OPERATING_MODE,
                ] {
                    bits.push(
                        telemetry
                            .get(key)
                            .expect("the channel is declared")
                            .to_bits(),
                    );
                }
            }
            bits
        };

        assert_eq!(
            run(96),
            run(192),
            "day 1 must be bit-identical across warm-up lengths: a difference is \
             the warm-up's stochastic state leaking into production",
        );
    }

    /// A heat-pump heater's flattened `curves` field reaches its inner HVAC
    /// core: the temperature curves, bounds, and per-stage FF bounds apply.
    #[test]
    fn heater_common_curves_reach_the_inner_hvac_core() {
        let mut typed = heater_typed_config();
        typed.common.curves = Some(crate::HvacCurveSetConfig {
            stages: vec![crate::HvacStageCurvesConfig {
                capacity_ft: Some([2.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                eir_ft: Some([0.5, 0.0, 0.0, 0.0, 0.0, 0.0]),
                bounds: Some(crate::HvacStageCurveBoundsConfig {
                    ff_min: Some(0.6),
                    ff_max: Some(1.2),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            bounds: Some(crate::HvacCurveBoundsConfig {
                x1_min_c: Some(16.0),
                x1_max_c: Some(26.0),
                ..Default::default()
            }),
            rated_point: None,
        });
        let cfg = EquipmentConfig::from_typed(
            "curves_heater".to_string(),
            "ASHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env(18.0, 5.0, 0.004)).unwrap();
        assert_eq!(eq.core.hvac.config.biquadratic_coeffs[0][0], 2.0);
        assert_eq!(eq.core.hvac.config.biquadratic_coeffs[1][0], 0.5);
        assert_eq!(eq.core.hvac.config.biquadratic_x1_bounds, (16.0, 26.0));
        assert_eq!(eq.core.hvac.config.stage_ff_bounds, Some(vec![(0.6, 1.2)]));
    }

    fn heater_test_ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        }
    }

    #[test]
    fn heater_design_airflow_defaults_to_own_max_and_rejects_invalid_values() {
        let environment = env(18.0, 5.0, 0.003);
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).expect("ASHP heater inits");
        let own_max = eq.core.hvac.config.airflow_m3_s_per_w * 8_000.0;
        assert!(
            (eq.core.hvac.config.design_airflow_m3_s - own_max).abs() < 1e-15,
            "an absent heater design airflow must default to own max: expected {own_max}, got {}",
            eq.core.hvac.config.design_airflow_m3_s
        );

        for bad in [0.0, -1.0, own_max * 0.5] {
            let bad_cfg = heater_config_with(|typed| {
                typed.common.design_airflow_m3_s = Some(bad);
            });
            let mut eq = ASHPHeater::new(bad_cfg.clone());
            let err = eq
                .init(&bad_cfg, &environment)
                .expect_err("an invalid heater design airflow must fail closed");
            assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");
        }

        let mut typed = heater_config()
            .typed::<HeatPumpHeaterConfig>()
            .expect("heater config deserializes");
        typed.common.design_airflow_m3_s = Some(f64::NAN);
        let err = typed
            .validate()
            .expect_err("a non-finite heater design airflow must fail validation");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");

        let explicit = own_max * 1.5;
        let explicit_cfg = heater_config_with(|typed| {
            typed.common.design_airflow_m3_s = Some(explicit);
        });
        let mut eq = ASHPHeater::new(explicit_cfg.clone());
        eq.init(&explicit_cfg, &environment)
            .expect("an explicit heater design airflow above own max is accepted");
        assert_eq!(eq.core.hvac.config.design_airflow_m3_s, explicit);

        let non_monotonic = heater_config_with(|typed| {
            typed.common.number_of_speeds = 2;
            typed.common.stage_heating_capacities_w = Some(vec![9_000.0, 6_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.design_airflow_m3_s =
                Some(7_000.0 * crate::hvac::AIRFLOW_HEATING_M3_S_PER_W);
        });
        let mut eq = ASHPHeater::new(non_monotonic.clone());
        let err = eq.init(&non_monotonic, &environment).expect_err(
            "design airflow below any primary stage's airflow must fail, not only below the final stage",
        );
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");
    }

    #[test]
    fn non_monotonic_heating_ladder_anchors_fan_power_and_er_airflow_to_primary_max() {
        let cfg = heater_config_with(|typed| {
            typed.common.heating_capacity_w = None;
            typed.common.number_of_speeds = 2;
            typed.common.stage_heating_capacities_w = Some(vec![9_000.0, 6_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(200.0);
            typed.common.airflow_m3_s_per_w = Some(4.0e-5);
            typed.hp_lockout_temp_c = Some(-20.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::Disabled,
                ..DefrostConfig::default()
            };
        });
        let environment = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        let own_max_airflow_m3_s = 9_000.0 * 4.0e-5;
        let max_stage_fan_w = eq.core.hvac.fan_power_w(own_max_airflow_m3_s);
        assert!(
            (max_stage_fan_w - 200.0).abs() < 1e-9,
            "declared fan power must anchor to the primary-stage maximum (9 kW), not the final stage (6 kW): got {max_stage_fan_w} W"
        );

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingER,
        })
        .unwrap();
        assert_eq!(eq.update_control(&environment), OperatingMode::HeatingER);
        eq.step(
            &environment,
            Duration::from_secs(60),
            &mut heater_test_ports(),
        )
        .unwrap();
        let er_fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(-1.0);
        assert!(
            (er_fan_w - 200.0).abs() < 1e-6,
            "ER-only must run at the primary-stage maximum (9 kW) airflow and draw 200 W: got {er_fan_w} W"
        );
    }

    #[test]
    fn er_only_uses_full_primary_heating_airflow_while_hp_and_er_uses_selected_stage() {
        let cfg = heater_config_with(|typed| {
            typed.common.heating_capacity_w = None;
            typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(200.0);
            typed.common.airflow_m3_s_per_w = Some(4.0e-5);
            typed.hp_lockout_temp_c = Some(-20.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::Disabled,
                ..DefrostConfig::default()
            };
        });
        let environment = env(18.0, 5.0, 0.003);

        let mut er_eq = ASHPHeater::new(cfg.clone());
        er_eq.init(&cfg, &environment).unwrap();
        er_eq
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::HeatingER,
            })
            .unwrap();
        assert_eq!(er_eq.update_control(&environment), OperatingMode::HeatingER);
        er_eq
            .step(
                &environment,
                Duration::from_secs(60),
                &mut heater_test_ports(),
            )
            .unwrap();
        assert!(
            (er_eq.telemetry().get(tk::FAN_KW).unwrap() - 200.0).abs() < 1e-6,
            "ER-only must run the full primary design airflow fan draw, got {:?}",
            er_eq.telemetry().get(tk::FAN_KW)
        );

        let mut hp_eq = ASHPHeater::new(cfg.clone());
        hp_eq.init(&cfg, &environment).unwrap();
        hp_eq
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::HeatingHPAndER,
            })
            .unwrap();
        assert_eq!(
            hp_eq.update_control(&environment),
            OperatingMode::HeatingHPAndER
        );
        hp_eq.core.hvac.runtime.last_speed_index = 0;
        hp_eq.core.hvac.runtime.last_speed_frac = 0.0;
        hp_eq
            .step(
                &environment,
                Duration::from_secs(60),
                &mut heater_test_ports(),
            )
            .unwrap();
        assert!(
            (hp_eq.telemetry().get(tk::FAN_KW).unwrap() - 25.0).abs() < 1e-6,
            "HeatingHPAndER must keep the selected Stage-0 compressor airflow fan draw, got {:?}",
            hp_eq.telemetry().get(tk::FAN_KW)
        );
    }

    #[test]
    fn er_only_previews_retain_full_primary_fan_heat_when_backup_sheds() {
        let cfg = heater_config_with(|typed| {
            typed.common.heating_capacity_w = None;
            typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(200.0);
            typed.common.airflow_m3_s_per_w = Some(4.0e-5);
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::Disabled,
                ..DefrostConfig::default()
            };
        });
        let mut cfg = cfg;
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
        let environment = env(18.0, 0.0, 0.0);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1_900.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.prepare_control(&environment);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 2_000.0,
            degraded: false,
        })
        .unwrap();
        // The 2000 W request splits into 1900 W of backup and 100 W of
        // blower heat. The 1900 W limit sheds the element and retains the
        // blower, so both preview paths must report delivery.
        assert!(
            eq.preview_hvac_call(&environment),
            "the thermostat ER-only preview must retain blower heat after the element sheds"
        );
        assert!(
            eq.ideal_capacity_has_delivery(&environment, 21.0, 2_000.0),
            "the solved-request predicate must retain the same post-shed fan heat"
        );

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingER,
        })
        .unwrap();
        eq.prepare_control(&environment);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 2_000.0,
            degraded: false,
        })
        .unwrap();
        assert!(
            eq.preview_hvac_call(&environment),
            "the forced ER-only preview must retain blower heat after the element sheds"
        );
        assert!(
            eq.ideal_capacity_has_delivery(&environment, 21.0, 2_000.0),
            "the forced solved-request predicate must retain the same post-shed fan heat"
        );
        assert_eq!(eq.update_control(&environment), OperatingMode::HeatingER);
        let mut ports = heater_test_ports();
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(eq.telemetry().get(tk::BACKUP_ER_KW), Some(0.0));
        assert!(
            (eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0) - 100.0).abs() < 1e-6,
            "the committing step must retain the 100 W part-load blower after shedding backup"
        );
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(100.0));
        assert_eq!(ports.thermal[0].sensible_gain_w, 100.0);
    }

    #[test]
    fn er_only_preview_retains_fan_heat_when_power_limit_sheds_backup() {
        let cfg = heater_config_with(|typed| {
            typed.common.heating_capacity_w = Some(8_000.0);
            typed.common.heating_eir = Some(0.33);
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.common.backup_eir = Some(1.0);
            typed.common.fan_power_w = Some(400.0);
            typed.common.airflow_m3_s_per_w = Some(4.0e-5);
            typed.common.hysteresis_c = Some(1.0);
            typed.hp_lockout_temp_c = Some(10.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_setpoint_offset_c = Some(0.0);
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::Disabled,
                ..DefrostConfig::default()
            };
        });
        let cold_env = env(18.0, 0.0, 0.0);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &cold_env).unwrap();
        assert_eq!(eq.update_control(&cold_env), OperatingMode::HeatingER);
        eq.step(&cold_env, Duration::from_secs(60), &mut heater_test_ports())
            .unwrap();

        // The 2000 W solver request splits into 1800 W of backup and 200 W of
        // fan power at this part load. The 1000 W limit must shed the on/off
        // element while retaining the 200 W blower and its delivered heat.
        let cycling_env = env(20.6, 0.0, 0.0);
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1_000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.prepare_control(&cycling_env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 2_000.0,
            degraded: false,
        })
        .unwrap();
        let preview = eq.preview_hvac_call(&cycling_env);

        assert_eq!(eq.update_control(&cycling_env), OperatingMode::HeatingER);
        let mut ports = heater_test_ports();
        eq.step(&cycling_env, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(eq.telemetry().get(tk::BACKUP_ER_KW), Some(0.0));
        assert!(
            (eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0) - 200.0).abs() < 1e-6,
            "the fixture must retain the part-load blower after shedding backup"
        );
        assert!(
            ports.thermal[0].sensible_gain_w > 0.0,
            "the committing step must deliver blower heat after shedding backup"
        );
        assert!(
            preview,
            "the delivery preview must retain blower heat that survives after backup is shed"
        );

        // Below even the blower's uncapped draw, the committing step scales
        // the remaining blower composition to the cap instead of dropping it.
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 100.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.prepare_control(&cycling_env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 2_000.0,
            degraded: false,
        })
        .unwrap();
        let scaled_preview = eq.preview_hvac_call(&cycling_env);
        assert_eq!(eq.update_control(&cycling_env), OperatingMode::HeatingER);
        let mut scaled_ports = heater_test_ports();
        eq.step(&cycling_env, Duration::from_secs(60), &mut scaled_ports)
            .unwrap();
        assert_eq!(eq.telemetry().get(tk::BACKUP_ER_KW), Some(0.0));
        assert!(
            (eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0) - 100.0).abs() < 1e-6,
            "the remaining blower must scale to the 100 W cap"
        );
        assert!(scaled_ports.thermal[0].sensible_gain_w > 0.0);
        assert!(
            scaled_preview,
            "the preview must retain blower heat scaled to the remaining cap"
        );
    }
    #[test]
    fn checkpoint_version_is_pinned_at_eleven() {
        assert_eq!(HEATER_CHECKPOINT_VERSION, 11);
        assert_eq!(
            <super::HeatPumpHeaterCore as Equipment>::checkpoint_version(),
            11
        );
        for (class, version) in [
            (
                "ASHP Heater",
                <super::ASHPHeater as Equipment>::checkpoint_version(),
            ),
            (
                "MSHP Heater",
                <super::MinisplitHeater as Equipment>::checkpoint_version(),
            ),
            (
                "GSHP Heater",
                <super::GshpHeater as Equipment>::checkpoint_version(),
            ),
            (
                "WSHP Heater",
                <super::WshpHeater as Equipment>::checkpoint_version(),
            ),
        ] {
            assert_eq!(version, 11, "{class}: wrapper checkpoint version");
        }
        for class in ["ASHP Heater", "MSHP Heater", "GSHP Heater", "WSHP Heater"] {
            let cfg = heater_class_config(class, HvacControllerMetadata::default());
            let mut eq = heater_for_class(class, &cfg);
            eq.init(&cfg, &env(18.0, 0.0, 0.003)).unwrap();
            let blob = eq.save_state().unwrap();
            assert_eq!(
                u32::from_le_bytes(blob[..4].try_into().unwrap()),
                11,
                "{class}"
            );
        }
    }

    fn heater_class_config(class: &str, metadata: HvacControllerMetadata) -> EquipmentConfig {
        let typed = match class {
            "ASHP Heater" => heater_typed_config(),
            "MSHP Heater" => mshp_typed_config(8_000.0),
            "GSHP Heater" | "WSHP Heater" => gshp_typed_config(),
            other => panic!("unknown heater class {other}"),
        };
        let mut cfg =
            EquipmentConfig::from_typed(class.to_string(), class.to_string(), typed).unwrap();
        add_identity_biquadratic_curves(&mut cfg);
        cfg.hvac_controller = metadata;
        cfg
    }

    fn heater_for_class(class: &str, cfg: &EquipmentConfig) -> Box<dyn Equipment> {
        match class {
            "ASHP Heater" => Box::new(ASHPHeater::new(cfg.clone())),
            "MSHP Heater" => Box::new(MinisplitHeater::new(cfg.clone())),
            "GSHP Heater" => Box::new(GshpHeater::new(cfg.clone())),
            "WSHP Heater" => Box::new(WshpHeater::new(cfg.clone())),
            other => panic!("unknown heater class {other}"),
        }
    }

    fn corrupt_heater_checkpoint(
        source: &dyn Equipment,
        valid: &[u8],
        mutate: impl FnOnce(&mut HeaterState),
    ) -> Vec<u8> {
        let mut state: HeaterState = load_versioned(
            valid,
            HEATER_CHECKPOINT_VERSION,
            "Heater",
            source.descriptor().id,
        )
        .unwrap();
        mutate(&mut state);
        try_save_versioned(&state, HEATER_CHECKPOINT_VERSION, "Heater").unwrap()
    }

    #[test]
    fn corrupt_heater_checkpoint_is_rejected_without_mutating_state() {
        let environment = env(18.0, 0.0, 0.003);
        for class in ["ASHP Heater", "MSHP Heater", "GSHP Heater", "WSHP Heater"] {
            let cfg = heater_class_config(class, HvacControllerMetadata::default());
            let mut source = heater_for_class(class, &cfg);
            source.init(&cfg, &environment).unwrap();
            let valid = source.save_state().unwrap();
            let corrupt = vec![
                (
                    "configured band out of range",
                    corrupt_heater_checkpoint(source.as_ref(), &valid, |state| {
                        state.controller =
                            HvacControllerSnapshot::new(state.controller.metadata(), 0.0);
                        state.thermostat_hysteresis_c = 0.0;
                    }),
                ),
                (
                    "runtime event band out of range",
                    corrupt_heater_checkpoint(source.as_ref(), &valid, |state| {
                        state.runtime_setpoints = Some(RuntimeSetpointOverride {
                            heating_c: Some(20.0),
                            cooling_c: None,
                            deadband_c: Some(0.05),
                        });
                        state.thermostat_hysteresis_c = 0.05;
                    }),
                ),
                (
                    "active hysteresis disagrees with restored bands",
                    corrupt_heater_checkpoint(source.as_ref(), &valid, |state| {
                        state.runtime_setpoints = None;
                        state.thermostat_hysteresis_c = 1.5;
                    }),
                ),
                (
                    "non-finite demand-response duration",
                    corrupt_heater_checkpoint(source.as_ref(), &valid, |state| {
                        state.dr_duration_remaining_s = Some(f64::NAN);
                    }),
                ),
                (
                    "non-positive demand-response duration",
                    corrupt_heater_checkpoint(source.as_ref(), &valid, |state| {
                        state.dr_duration_remaining_s = Some(0.0);
                    }),
                ),
            ];

            let mut target = heater_for_class(class, &cfg);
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
            let before_core = target.core_output().clone();
            let before_telemetry = target.telemetry().clone();
            let before_controller = target.hvac_controller();

            for (label, blob) in &corrupt {
                let err = target
                    .load_state(blob)
                    .expect_err(&format!("{class}: {label} must be rejected"));
                assert!(
                    matches!(
                        err,
                        HaresError::ThermostatBand { .. }
                            | HaresError::Equipment(_)
                            | HaresError::Control(_)
                    ),
                    "{class}: {label}: {err:?}"
                );
                assert_eq!(
                    target.save_state().unwrap(),
                    before_state,
                    "{class}: {label}"
                );
                assert_eq!(*target.core_output(), before_core, "{class}: {label}");
                assert_eq!(*target.telemetry(), before_telemetry, "{class}: {label}");
                assert_eq!(
                    target.hvac_controller(),
                    before_controller,
                    "{class}: {label}"
                );
            }
        }
    }

    #[test]
    fn mini_split_heat_pump_heater_rejects_live_duct_sealing() {
        let cfg = heater_config_with(|typed| typed.common.is_mini_split = true);
        let mut eq = MinisplitHeater::new(cfg.clone());
        eq.init(&cfg, &env(18.0, 5.0, 0.004)).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            &mut eq,
            "mini-split heat pump heater",
        );
    }
}

#[cfg(test)]
mod ideal_capacity_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, FuelType, GridState, OperatingMode, PortSlots,
        ThermalAccumulator, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::{ASHPHeater, GshpHeater};
    use crate::hvac::SpeedControlMode;
    use crate::{DefrostConfig, Equipment, EquipmentConfig, HvacSetpointConfig};

    /// Build an `EnvironmentState` with a configurable zone temperature and time resolution.
    /// OAT is held above the HP lockout (default -17.78°C) and above the ER lockout
    /// (default 4.44°C) so only HP heating is active -- isolating the duty-cycle behaviour.
    fn make_env(zone_temp_c: f64, time_res_s: i64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 8.0,
                outdoor_humidity_ratio: 0.004,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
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

    /// HP heater with setpoint=21°C, hysteresis=1°C, no ER strip heat (backup_capacity_w=0),
    /// OAT above ER lockout so only the HP compressor runs.
    fn heater_config() -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "HP Heater".to_string(),
            "ASHP Heater".to_string(),
            crate::HeatPumpHeaterConfig {
                reject_unknown_keys: crate::RejectUnknownKeys,
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    equipment_id: None,
                    zone_id: Some(1),
                    heating_capacity_w: Some(8_000.0),
                    heating_eir: Some(0.33),
                    stage_heating_capacities_w: None,
                    stage_heating_eirs: None,
                    backup_fuel: None,
                    backup_capacity_w: Some(0.0),
                    backup_eir: None,
                    fraction_heating_load_served: None,
                    cooling_capacity_w: None,
                    cooling_eir: None,
                    stage_cooling_capacities_w: None,
                    stage_cooling_eirs: None,
                    fraction_cooling_load_served: None,
                    number_of_speeds: 1,
                    is_mini_split: false,
                    shr: None,
                    fan_power_w: None,
                    fan_power_w_per_cfm: None,
                    airflow_m3_s_per_w: None,
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    hysteresis_c: Some(1.0),
                    duct: Default::default(),
                    biquadratic_x1_min: None,
                    biquadratic_x1_max: None,
                    biquadratic_x2_min: None,
                    biquadratic_x2_max: None,
                    ff_min: None,
                    ff_max: None,
                    plf_min: None,
                    plf_max: None,
                    min_compressor_fraction: None,
                    eir_part_load_benefit: None,
                    er_stages: 1,
                    charge_defect_ratio: None,
                    ..Default::default()
                },
                hp_lockout_temp_c: None,
                er_lockout_temp_c: None,
                max_oat_supplemental_c: None,
                er_setpoint_offset_c: None,
                er_hard_lockout_time_s: None,
                er_soft_lockout_time_s: None,
                heating_shr: None,
                capacity_ratio_at_17f: None,
                heating_capacity_retention_fraction: None,
                heating_capacity_retention_temp_c: None,
                defrost: DefrostConfig::default(),
                crankcase_capacity_curve_coeffs: None,
                crankcase_heater_threshold_c: None,
                crankcase_heater_w: None,
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        cfg
    }

    fn make_ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        }
    }

    // At 60 s timestep the unified ideal path honors a solver request for half
    // rated capacity (4000 W of 8000 W), producing fractional RTF.
    #[test]
    fn fine_timestep_ideal_capacity_signal_produces_fractional_rtf() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        // 19°C is below FSM turn-on threshold of 20°C.
        let env = make_env(19.0, 60);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut make_ports())
            .unwrap();

        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        assert!(
            (rtf - 0.5 / 0.875).abs() < 1e-6,
            "half-rated request at 60 s must produce RTF = PLR/PLF = 0.571, got {rtf}"
        );
    }

    #[test]
    fn fine_timestep_zero_and_wrong_sign_requests_hold_off_step_bookkeeping() {
        for (label, request_w) in [("zero", 0.0), ("wrong sign", -3_000.0)] {
            let cfg = heater_config();
            let mut eq = ASHPHeater::new(cfg.clone());
            let env = make_env(19.0, 60);
            eq.init(&cfg, &env).unwrap();
            eq.core.defrost_cycle_tracker.state =
                crate::hvac::heat_pump::defrost::DefrostCycleState::Defrosting;
            eq.core.defrost_cycle_tracker.defrost_elapsed_s = 30.0;
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&env);
            let mut ports = make_ports();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

            assert!(ports.thermal[0].sensible_gain_w.abs() < 1e-9);
            assert_eq!(
                (
                    eq.core.run_time_s,
                    eq.core.cycle_on_steps,
                    eq.core.cycle_off_steps
                ),
                (0.0, 0, 1),
                "{label}: a request with no authorized heat must be an off step"
            );
            assert_eq!(
                eq.core.hvac.runtime.time_at_current_speed_s, 0.0,
                "{label}: a held-off step must not advance speed dwell"
            );
            assert_eq!(
                eq.core.defrost_cycle_tracker.defrost_elapsed_s, 30.0,
                "{label}: a held-off step must not advance the defrost event clock"
            );
            assert!(
                eq.core.defrost_cycle_tracker.is_defrosting(),
                "{label}: a held-off step must not complete the defrost event"
            );
        }
    }

    #[test]
    fn zero_capacity_ideal_request_holds_off_step_bookkeeping() {
        let base = heater_config();
        let mut typed = base.typed::<crate::HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.heating_capacity_w = Some(10_000.0);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
        typed.common.capacity_biquadratic_coeffs = Some("[[1,0,0,0.1,0,0]]".to_string());
        typed.common.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        typed.hp_lockout_temp_c = Some(-100.0);
        let cfg = EquipmentConfig::from_typed(
            "zero-capacity heater".to_string(),
            "ASHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut env = make_env(18.0, 60);
        env.weather.outdoor_temp_c = -20.0;
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        let mut ports = make_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(eq.telemetry().get(tk::CAP_RATIO), Some(0.0));
        assert!(ports.thermal[0].sensible_gain_w.abs() < 1e-9);
        assert_eq!(
            (
                eq.core.run_time_s,
                eq.core.cycle_on_steps,
                eq.core.cycle_off_steps
            ),
            (0.0, 0, 1),
            "a request with no feasible coil or fan delivery must be an off step"
        );
        assert_eq!(eq.core.hvac.runtime.time_at_current_speed_s, 0.0);
        assert!(
            !eq.core.hvac.runtime.startup.was_on,
            "a no-solution step must leave the next compressor start rested"
        );
        let crankcase_w = eq.telemetry().get(tk::CRANKCASE_KW).unwrap();
        assert!(crankcase_w > 0.0, "the cold standby heater must stay live");
        assert_eq!(
            eq.nominal_electric_draw_w(),
            Some(crankcase_w),
            "hold-off must retain the standby draw's nominal aggregation weight"
        );
    }

    #[test]
    fn single_speed_standalone_heating_call_runs_full_duty_while_mode_is_heating() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        // Step 1: force entry into Heating mode.
        let env_cold = make_env(19.0, 60);
        eq.init(&cfg, &env_cold).unwrap();
        eq.update_control(&env_cold);
        eq.step(&env_cold, Duration::from_secs(60), &mut make_ports())
            .unwrap();

        // Step 2: keep zone between turn-on and turn-off thresholds so FSM
        // remains in Heating hold. A direct call with no solver request is
        // starved, so the single-speed unit runs full duty with RTF = 1.0.
        let env_hold = make_env(20.9, 60);
        eq.update_control(&env_hold);
        eq.step(&env_hold, Duration::from_secs(60), &mut make_ports())
            .unwrap();

        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        assert!(
            (rtf - 1.0).abs() < 1e-9,
            "standalone heating call without a solver request must run full duty, got RTF {rtf}"
        );
    }

    // At 900 s timestep (coarse resolution), a solver-provided IdealCapacity signal for
    // half the rated capacity (4000 W of 8000 W rated) produces fractional RTF.
    // Flow: apply signal → update_control (use_ideal=true, FSM enters Heating at 19°C) →
    //   ideal_capacity_w=4000 > 0 → load_ratio = 4000/8000 = 0.5 → RTF = PLR/PLF.
    #[test]
    fn coarse_timestep_ideal_signal_produces_fractional_rtf() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        // 19°C is below FSM turn-on threshold of 20°C; FSM enters Heating.
        let env = make_env(19.0, 900);
        eq.init(&cfg, &env).unwrap();
        // Half rated capacity: 4000 W of 8000 W rated → load_ratio = 0.5.
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        // Flat biquadratic [1,0,0,0,0,0] → cap_ratio=1.0, PLR = 4000/8000 = 0.5.
        // The runtime fraction carries the part-load degradation:
        // PLF = 1 - Cd (1 - PLR) = 1 - 0.25 x 0.5 = 0.875, RTF = PLR / PLF
        // (EnergyPlus DXCoils.cc:9859).
        assert!(
            (rtf - 0.5 / 0.875).abs() < 1e-6,
            "IdealCapacity=4000 W at 900 s (half rated) must produce RTF = PLR/PLF = \
             0.571, got {rtf}"
        );
    }

    // At 900 s timestep, ideal-capacity control must be able to engage heating
    // from thermostat deadband. This prevents a control deadlock where mode
    // stays Deadband and ideal capacity never gets applied.
    #[test]
    fn coarse_timestep_ideal_signal_engages_from_deadband_band() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        // 20.5C is above turn-on (20.0C) and below setpoint (21.0C): FSM deadband.
        let env = make_env(20.5, 900);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let mode = eq.telemetry().get(tk::OPERATING_MODE).unwrap_or(-1.0);
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        assert!(
            mode > 0.0,
            "ideal-capacity signal at coarse timestep must activate heating from deadband; mode={mode}"
        );
        assert!(
            rtf > 0.0,
            "ideal-capacity signal at coarse timestep must produce nonzero runtime from deadband; rtf={rtf}"
        );
    }

    // At 60 s timestep, ideal-capacity control must likewise engage heating from
    // the thermostat deadband when the solver requests capacity.
    #[test]
    fn fine_timestep_ideal_signal_engages_from_deadband_band() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = make_env(20.5, 60);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut make_ports())
            .unwrap();

        let mode = eq.telemetry().get(tk::OPERATING_MODE).unwrap_or(-1.0);
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        assert!(
            mode > 0.0,
            "ideal-capacity signal at 60 s must activate heating from deadband; mode={mode}"
        );
        assert!(
            rtf > 0.0,
            "ideal-capacity signal at 60 s must produce nonzero runtime from deadband; rtf={rtf}"
        );
    }

    // At 900 s timestep with no solver signal and zone above the heating setpoint,
    // the thermostat stays Deadband → heater is off regardless of timestep resolution.
    #[test]
    fn coarse_timestep_no_signal_above_setpoint_produces_zero_rtf() {
        let cfg = heater_config();
        let mut eq = ASHPHeater::new(cfg.clone());
        // 22°C is above setpoint (21°C); FSM stays Deadband, no heating demand.
        let env = make_env(22.0, 900);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(-1.0);
        assert_eq!(
            rtf, 0.0,
            "900 s timestep with zone above heating setpoint must produce RTF=0.0, got {rtf}"
        );
    }

    // Build a config with backup ER and OAT below the ER lockout threshold.
    // Identity biquadratic curves (cap_ratio = 1.0) so capacity is exactly rated.
    fn heater_config_with_er() -> EquipmentConfig {
        ideal_er_ashp_config(4_000.0, 0.0, 1, None)
    }

    /// ASHP heater with backup at OAT below its 10 C ER lockout. HP rated 6000 W
    /// with identity curves; `backup_w` is the element rating, `fan_w` the rated
    /// blower draw, `er_stages` the discrete element stages, and `backup_fuel`
    /// selects dual-fuel (gas) instead of electric resistance.
    fn ideal_er_ashp_config(
        backup_w: f64,
        fan_w: f64,
        er_stages: u8,
        backup_fuel: Option<FuelType>,
    ) -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "HP Heater ER".to_string(),
            "ASHP Heater".to_string(),
            crate::HeatPumpHeaterConfig {
                reject_unknown_keys: crate::RejectUnknownKeys,
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    equipment_id: None,
                    zone_id: Some(1),
                    heating_capacity_w: Some(6_000.0),
                    heating_eir: Some(0.33),
                    stage_heating_capacities_w: None,
                    stage_heating_eirs: None,
                    backup_fuel,
                    backup_capacity_w: Some(backup_w),
                    backup_eir: Some(1.0),
                    fraction_heating_load_served: None,
                    cooling_capacity_w: None,
                    cooling_eir: None,
                    stage_cooling_capacities_w: None,
                    stage_cooling_eirs: None,
                    fraction_cooling_load_served: None,
                    number_of_speeds: 1,
                    is_mini_split: false,
                    shr: None,
                    fan_power_w: Some(fan_w),
                    fan_power_w_per_cfm: None,
                    airflow_m3_s_per_w: None,
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    hysteresis_c: Some(1.0),
                    duct: Default::default(),
                    biquadratic_x1_min: None,
                    biquadratic_x1_max: None,
                    biquadratic_x2_min: None,
                    biquadratic_x2_max: None,
                    ff_min: None,
                    ff_max: None,
                    plf_min: None,
                    plf_max: None,
                    min_compressor_fraction: None,
                    eir_part_load_benefit: None,
                    er_stages,
                    charge_defect_ratio: None,
                    ..Default::default()
                },
                hp_lockout_temp_c: None,
                er_lockout_temp_c: Some(10.0),
                max_oat_supplemental_c: Some(21.0),
                er_setpoint_offset_c: Some(3.0),
                er_hard_lockout_time_s: None,
                er_soft_lockout_time_s: None,
                heating_shr: None,
                capacity_ratio_at_17f: None,
                heating_capacity_retention_fraction: None,
                heating_capacity_retention_temp_c: None,
                defrost: DefrostConfig::default(),
                crankcase_capacity_curve_coeffs: None,
                crankcase_heater_threshold_c: None,
                crankcase_heater_w: None,
            },
        )
        .unwrap();
        // Identity curves: cap_ratio = 1.0, eir_ratio = 1.0
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
        cfg
    }

    // In ideal mode with HP partially covering the load, ER provides only the
    // residual gap (ideal_w - hp_w), not a proportional share of the full request.
    //
    // Setup: HP rated=6000 W, ER rated=4000 W, OAT=0°C (below er_lockout 10°C),
    // fan=0 W. Solver injects 8000 W ideal. HP available = 6000 W (identity curve),
    // so ER must fill exactly 2000 W. The total delivered (hp + er) must equal
    // ideal_w, and er = ideal - hp exactly.
    #[test]
    fn ideal_mode_er_fills_residual_not_proportional() {
        const ER_RATED_W: f64 = 4_000.0;
        const IDEAL_W: f64 = 8_000.0;

        let cfg = heater_config_with_er();
        let mut eq = ASHPHeater::new(cfg.clone());
        // OAT=0°C: below ER lockout (10°C) so ER is temperature-permitted.
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 0.0;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: IDEAL_W,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);

        // ER must be active (load exceeds HP capacity).
        assert!(
            er_w > 0.0,
            "ER must be active when ideal demand exceeds HP capacity"
        );
        // ER fills the residual exactly: the delivered total equals the ideal
        // request, and the residual never exceeds the rated element.
        let residual = (IDEAL_W - hp_w).clamp(0.0, ER_RATED_W);
        assert!(
            (er_w - residual).abs() < 1e-6,
            "ER must fill the residual gap exactly ({residual:.1} W); got {er_w:.1} W"
        );
        assert!(
            (hp_w + er_w - IDEAL_W).abs() < 1e-6,
            "the delivered total (hp + er) must equal the {IDEAL_W:.0} W ideal request; \
             got {:.1} W",
            hp_w + er_w
        );
        assert!(
            er_w <= ER_RATED_W + 1e-6,
            "ER must not exceed rated capacity ({ER_RATED_W:.0} W); got {er_w:.1} W"
        );
    }

    // In ideal mode when the HP can fully cover the ideal demand, ER must stay off
    // even if the zone temperature is far below the ER setpoint offset threshold.
    //
    // Setup: HP rated=6000 W, ER rated=4000 W, OAT=0°C.
    // Solver injects 4000 W (< HP rated=6000 W). HP can cover it alone.
    // er_setpoint_offset_c=3.0 so zone (18°C) is well below er_turn_on (21-3=18°C):
    // thermostat-based logic would fire ER, but ideal logic must suppress it.
    #[test]
    fn ideal_mode_er_only_when_hp_cannot_cover_load() {
        const IDEAL_W: f64 = 4_000.0;

        let cfg = heater_config_with_er();
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 0.0;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: IDEAL_W,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(f64::NAN);
        assert!(
            er_w < 1e-6,
            "ER must stay off when HP can cover the full ideal demand ({IDEAL_W:.0} W < HP rated 6000 W); \
             got er_capacity_w={er_w:.1} W"
        );
    }

    /// A zero-capacity backup configuration stays disabled in ideal mode: the
    /// heat pump serves what it can, no phantom ER heat or stages appear, and
    /// every published capacity remains finite.
    #[test]
    fn ideal_mode_without_backup_leaves_er_disabled() {
        let cfg = ideal_er_ashp_config(0.0, 300.0, 1, None);
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 7.0;
            e.weather.outdoor_humidity_ratio = 0.002;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 8_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::ER_STAGES_ON), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::BACKUP_ER_KW), Some(0.0));
        for key in [tk::HP_CAPACITY_W, tk::FAN_KW, tk::THERMAL_OUTPUT_W] {
            let value = eq.telemetry().get(key).unwrap_or(f64::NAN);
            assert!(value.is_finite(), "{key} must stay finite, got {value}");
        }
    }

    // VariableSpeedIdeal: ER demand compares the request with the unit's
    // current-condition maximum, not the initially selected lower stage.
    //
    // Setup: is_mini_split=true forces VariableSpeedIdeal.
    //   stage_heating_capacities_w = [5000, 10000] (two explicit stages kept as-is)
    //   ER rated = 4000 W, OAT below ER lockout threshold.
    //   Solver injects 7000 W.
    //
    //   Unit maximum = 10000 W > 7000 W request → ER stays off.
    #[test]
    fn variable_speed_ideal_er_decision_uses_unit_maximum_capacity() {
        const IDEAL_W: f64 = 7_000.0;

        let mut cfg = EquipmentConfig::from_typed(
            "VS HP ER".to_string(),
            "ASHP Heater".to_string(),
            crate::HeatPumpHeaterConfig {
                reject_unknown_keys: crate::RejectUnknownKeys,
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    equipment_id: None,
                    zone_id: Some(1),
                    heating_capacity_w: None,
                    heating_eir: Some(0.33),
                    stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                    stage_heating_eirs: Some(vec![0.33, 0.33]),
                    backup_fuel: None,
                    backup_capacity_w: Some(4_000.0),
                    backup_eir: Some(1.0),
                    fraction_heating_load_served: None,
                    cooling_capacity_w: None,
                    cooling_eir: None,
                    stage_cooling_capacities_w: None,
                    stage_cooling_eirs: None,
                    fraction_cooling_load_served: None,
                    number_of_speeds: 2,
                    // is_mini_split forces VariableSpeedIdeal mode regardless of number_of_speeds.
                    is_mini_split: true,
                    shr: None,
                    fan_power_w: Some(0.0),
                    fan_power_w_per_cfm: None,
                    airflow_m3_s_per_w: None,
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    hysteresis_c: Some(1.0),
                    duct: Default::default(),
                    biquadratic_x1_min: None,
                    biquadratic_x1_max: None,
                    biquadratic_x2_min: None,
                    biquadratic_x2_max: None,
                    ff_min: None,
                    ff_max: None,
                    plf_min: None,
                    plf_max: None,
                    min_compressor_fraction: None,
                    eir_part_load_benefit: None,
                    er_stages: 1,
                    charge_defect_ratio: None,
                    ..Default::default()
                },
                hp_lockout_temp_c: None,
                er_lockout_temp_c: Some(5.0),
                max_oat_supplemental_c: Some(21.0),
                er_setpoint_offset_c: Some(3.0),
                er_hard_lockout_time_s: None,
                er_soft_lockout_time_s: None,
                heating_shr: None,
                capacity_ratio_at_17f: None,
                heating_capacity_retention_fraction: None,
                heating_capacity_retention_temp_c: None,
                defrost: DefrostConfig::default(),
                crankcase_capacity_curve_coeffs: None,
                crankcase_heater_threshold_c: None,
                crankcase_heater_w: None,
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());

        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 0.0;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: IDEAL_W,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(f64::NAN);
        // Unit maximum = 10000 W > 7000 W ideal → ER must stay off.
        assert!(
            er_w < 1e-6,
            "ER must stay off when unit maximum capacity (10000 W) covers ideal demand \
             ({IDEAL_W:.0} W); er_capacity_w={er_w:.1} W"
        );
    }

    fn variable_speed_heating_config_with(
        mutate: impl FnOnce(&mut crate::HeatPumpHeaterConfig),
    ) -> EquipmentConfig {
        let mut typed = crate::HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: crate::HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: None,
                heating_eir: Some(0.33),
                stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                stage_heating_eirs: Some(vec![0.33, 0.33]),
                backup_capacity_w: Some(0.0),
                number_of_speeds: 2,
                is_mini_split: true,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                ..Default::default()
            },
            ..Default::default()
        };
        mutate(&mut typed);
        let mut cfg =
            EquipmentConfig::from_typed("VS HP".to_string(), "ASHP Heater".to_string(), typed)
                .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0],[3,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        cfg
    }

    fn variable_speed_heating_config() -> EquipmentConfig {
        variable_speed_heating_config_with(|_| {})
    }

    /// Variable-speed heating without a PLF curve keeps identity PLF after
    /// the real equipment initialization has selected its final speed mode.
    #[test]
    fn variable_speed_heating_without_plf_curve_keeps_identity_after_init() {
        let cfg = variable_speed_heating_config();
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        assert!(eq.core.hvac.config.eir_plr_coefficients.is_none());

        for plr in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let plf = eq.core.hvac.part_load_factor_for_stage(plr, 0);
            assert!(
                (plf - 1.0).abs() < 1e-12,
                "no-curve variable-speed heating must keep PLF 1.0 at PLR={plr}; got {plf}"
            );
        }
    }

    /// A mini-split heater's capacity and EIR curves blend across the speed
    /// bracket by the selection's `speed_frac`: at speed_index 0 with
    /// speed_frac 0.5 the delivered capacity is the midpoint of the stage-0 and
    /// stage-1 curves, not the low stage's curve alone.
    #[test]
    fn variable_speed_ideal_heating_blends_curves_across_the_bracket() {
        let cfg = variable_speed_heating_config();
        let env = {
            let mut e = make_env(18.0, 60);
            // Warm outdoor air: no defrost, HP available.
            e.weather.outdoor_temp_c = 12.0;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.core.hvac.runtime.last_speed_index = 0;
        eq.core.hvac.runtime.last_speed_frac = 0.5;
        eq.core.hvac.runtime.duty_cycle = 1.0;
        eq.core.operating_mode = OperatingMode::HeatingHP;
        eq.step(&env, Duration::from_secs(60), &mut make_ports())
            .unwrap();

        // Interpolated stage capacity 5000*0.5 + 10000*0.5 = 7500 W; blended
        // cap_ratio 1.0*0.5 + 3.0*0.5 = 2.0; duty 1.0 -> 15000 W delivered.
        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (hp_w - 15_000.0).abs() < 1.0,
            "mini-split heating at speed_frac 0.5 must blend the capacity curve to 15000 W; got {hp_w:.1} W"
        );
    }

    /// Ideal heating selects the request's bracket from the curve-corrected
    /// capacities. Here those capacities are 5 kW and 30 kW, so a 7.5 kW
    /// request belongs one tenth of the way from stage 0 to stage 1.
    #[test]
    fn variable_speed_ideal_heating_selects_curve_corrected_request_bracket() {
        let cfg = variable_speed_heating_config();
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 12.0;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 7_500.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let actual_index = eq.telemetry().get(tk::SPEED_INDEX).unwrap() as usize;
        let actual_frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap();
        assert!(
            actual_index == 0 && (actual_frac - 0.1).abs() < 1e-12,
            "a 7500 W request must select stage 0 at fraction 0.1 from the \
             curve-corrected [5000, 30000] W ladder; got stage {actual_index} \
             at fraction {actual_frac}"
        );
    }

    /// The curve-aware bracket supplies the operating point, but ideal heating
    /// delivers the solver's request when the blended bracket product differs,
    /// up to the highest stage's curve-corrected capacity of 30 kW.
    #[test]
    fn variable_speed_ideal_heating_delivers_solver_requested_capacity() {
        for (request_w, expected_w) in [(7_500.0, 7_500.0), (35_000.0, 30_000.0)] {
            let cfg = variable_speed_heating_config();
            let env = {
                let mut e = make_env(18.0, 900);
                e.weather.outdoor_temp_c = 12.0;
                e
            };
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&env);
            eq.step(&env, Duration::from_secs(900), &mut make_ports())
                .unwrap();

            let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
            assert!(
                (hp_w - expected_w).abs() < 1e-6,
                "a {request_w} W ideal request must deliver {expected_w} W; got {hp_w:.6} W"
            );
        }
    }

    /// Applying the external capacity limit before bracket selection can move
    /// the delivered request into lowest-stage cycling. The operating point
    /// must retain that capped request's PLR rather than recomputing it from
    /// the uncapped solver request.
    #[test]
    fn variable_speed_capacity_limit_preserves_lowest_stage_cycling() {
        let cfg = variable_speed_heating_config_with(|typed| {
            typed.common.eir_plr_coefficients = Some("[[0.5,0.5,0],[1,0,0]]".to_string());
            typed.common.plf_min = Some(0.2);
        });
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 12.0;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.05 })
            .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 7_500.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
        assert!(
            (hp_w - 1_500.0).abs() < 1e-6,
            "the capped request must deliver 1500 W; got {hp_w} W"
        );
        assert!(
            (plr - 0.3).abs() < 1e-12,
            "the capped request must cycle at PLR 0.3; got {plr}"
        );
        assert!(
            (plf - 0.65).abs() < 1e-12,
            "PLR 0.3 must evaluate PLF 0.65; got {plf}"
        );
        assert!(
            (rtf - 0.3 / 0.65).abs() < 1e-12,
            "runtime fraction must be PLR/PLF; got {rtf}"
        );
    }

    fn ideal_electric_w(eq: &ASHPHeater) -> f64 {
        eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0)
    }

    mod defrost_tests;
    mod discrete_heating_staging_tests;
    mod dynamic_duct_tests;

    /// A blended bracket below the request does not imply that backup heat is
    /// needed: the highest stage can cover 7.5 kW, so ideal control delivers it
    /// through the heat pump without energizing resistance backup.
    #[test]
    fn variable_speed_ideal_heating_does_not_use_backup_for_bracket_mismatch() {
        let cfg = variable_speed_heating_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.er_lockout_temp_c = Some(20.0);
        });
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 12.0;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 7_500.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        assert!((eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0) - 7_500.0).abs() < 1e-6);
        assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0), 0.0);
        assert_eq!(
            eq.telemetry().get(tk::OPERATING_MODE),
            Some(OperatingMode::HeatingHP.as_code()),
            "backup must not energize when the unit maximum covers the request"
        );
    }

    /// When `startup_cd > 0` on a cold start and an ideal variable-speed
    /// heating request exceeds `ideal_ceiling`, startup degradation must apply
    /// after clamping to `ideal_ceiling` so delivered capacity is degraded
    /// below `ideal_ceiling`.
    #[test]
    fn variable_speed_ideal_heating_applies_startup_degradation_after_ceiling_clamp() {
        let mut cfg = variable_speed_heating_config();
        let startup_cd = 0.25_f64;
        cfg.test_extras_mut()
            .insert("startup_cd".to_string(), startup_cd.into());
        let env = {
            let mut e = make_env(18.0, 60);
            e.weather.outdoor_temp_c = 12.0;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        // Curve-corrected top-stage ceiling is 30_000 W; request 100_000 W so
        // multiplying before clamping would still saturate at 30_000 W.
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 100_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut make_ports())
            .unwrap();

        let ideal_ceiling = 30_000.0;
        let t_full = 20.0 * startup_cd + 0.4;
        let expected_mult =
            (-1.025_f64 * (-3.799_36_f64 * 0.5 / t_full).exp() + 1.025).clamp(0.0, 1.0);
        assert!(expected_mult < 1.0, "cold start must degrade capacity");
        let expected_w = ideal_ceiling * expected_mult;
        let delivered_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        assert!(
            delivered_w < ideal_ceiling,
            "cold-start delivery ({delivered_w:.2} W) must be degraded below ceiling ({ideal_ceiling:.2} W)"
        );
        assert!(
            (delivered_w - expected_w).abs() < 1.0,
            "expected ideal_ceiling * startup_multiplier = {expected_w:.2} W, got {delivered_w:.2} W"
        );
    }

    // In ideal+ER mode, HP must run at full available capacity first; ER fills
    // the residual. The PLR denominator for HP must be steady_capacity_w alone,
    // not steady_capacity_w + backup_capacity_w.
    //
    // Setup: HP rated=6000 W, ER rated=4000 W. Solver injects 8000 W.
    // Identity biquadratic curves: steady_capacity_w = 6000 W.
    //
    //   Pre-fix: plr = 8000 / (6000 + 4000) = 0.8 → hp_w = 6000 * 0.8 = 4800 W (throttled)
    //   Post-fix: plr = min(8000 / 6000, 1.0) = 1.0 → hp_w = 6000 * 1.0 = 6000 W (full)
    //             er_w = (8000 - 6000).min(4000) = 2000 W
    #[test]
    fn ideal_er_mode_hp_runs_at_full_plr_not_throttled_by_er_denominator() {
        const HP_RATED_W: f64 = 6_000.0;
        const IDEAL_W: f64 = 8_000.0;

        let cfg = heater_config_with_er();
        let mut eq = ASHPHeater::new(cfg.clone());
        // OAT=7°C: above defrost threshold (4.44°C) so no defrost; below ER lockout (10°C) so ER allowed.
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 7.0;
            e.weather.outdoor_humidity_ratio = 0.002;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: IDEAL_W,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let defrost_active = eq.telemetry().get(tk::DEFROST_ACTIVE).unwrap_or(0.0);

        assert_eq!(defrost_active, 0.0, "OAT=7°C must not trigger defrost");

        // HP must run at full rated capacity (PLR=1.0).
        assert!(
            hp_w >= HP_RATED_W * 0.99,
            "HP must run at full capacity ({HP_RATED_W:.0} W); got {hp_w:.1} W -- \
             Bug 2 fix: HP PLR denominator must not include ER capacity"
        );
        // ER fills the 2000 W residual exactly (fan = 0 in this fixture), which is
        // within the 4000 W element rating. The primary purpose of this test is the
        // HP PLR assertion above; fan-heat balance is covered by the dedicated tests.
        const ER_RATED_W: f64 = 4_000.0;
        assert!(
            er_w > 0.0 && er_w <= ER_RATED_W + 1.0,
            "ER must be active (≤{ER_RATED_W:.0} W rated) when residual > 0; got {er_w:.1} W"
        );
    }

    /// The ideal-mode ER element fills the residual after HP capacity and indoor
    /// fan heat, both of which are delivered to the zone. With HP rated 6000 W,
    /// fan 300 W and an 8000 W request, HP runs at full 6000 W, the fan draws
    /// 300 W, and the element fills the remaining 1700 W so the gross output lands
    /// exactly on the request.
    #[test]
    fn ideal_hp_and_er_subtract_fan_heat_from_the_residual() {
        const HP_RATED_W: f64 = 6_000.0;
        const FAN_W: f64 = 300.0;
        const REQUEST_W: f64 = 8_000.0;

        let cfg = ideal_er_ashp_config(4_000.0, FAN_W, 1, None);
        let mut eq = ASHPHeater::new(cfg.clone());
        // OAT=7 C: above defrost, below the 10 C ER lockout, so HP and ER both run.
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 7.0;
            e.weather.outdoor_humidity_ratio = 0.002;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::HeatingHPAndER,
            "a request above the HP rating must run HP and ER together"
        );
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        assert!(
            hp_w >= HP_RATED_W * 0.99,
            "HP must run at full capacity ({HP_RATED_W:.0} W), got {hp_w:.1} W"
        );
        assert!(
            (fan_w - FAN_W).abs() < 1e-6,
            "the fan must draw its rated {FAN_W:.0} W at full HP load, got {fan_w:.1} W"
        );
        assert!(
            (er_w - (REQUEST_W - HP_RATED_W - FAN_W)).abs() < 1e-6,
            "ER must fill the {:.0} W residual after HP and fan heat, got {er_w:.1} W",
            REQUEST_W - HP_RATED_W - FAN_W
        );
        assert!(
            (hp_w + er_w + fan_w - REQUEST_W).abs() < 1e-6,
            "hp + er + fan must land on the {REQUEST_W:.0} W request, got {:.1} W",
            hp_w + er_w + fan_w
        );
        assert_eq!(eq.telemetry().get(tk::ER_STAGES_ON), Some(1.0));
    }

    /// Above the combined capacity the ER element clamps to its rating and every
    /// element stage reports on; the shortfall beyond HP + ER + fan is real unmet
    /// load, not a control artifact.
    #[test]
    fn ideal_hp_and_er_clamp_er_to_backup_at_saturation() {
        const BACKUP_W: f64 = 4_000.0;
        const FAN_W: f64 = 300.0;
        const REQUEST_W: f64 = 12_000.0;

        let cfg = ideal_er_ashp_config(BACKUP_W, FAN_W, 2, None);
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 7.0;
            e.weather.outdoor_humidity_ratio = 0.002;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (er_w - BACKUP_W).abs() < 1e-6,
            "ER must clamp to its {BACKUP_W:.0} W rating at saturation, got {er_w:.1} W"
        );
        assert_eq!(
            eq.telemetry().get(tk::ER_STAGES_ON),
            Some(2.0),
            "at saturation every element stage must report on"
        );
        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        assert!(
            hp_w + er_w + fan_w < REQUEST_W,
            "a request beyond combined capacity must leave a real shortfall, got {:.1} W",
            hp_w + er_w + fan_w
        );
    }

    /// A 60 s solver request beyond combined capacity saturates the backup
    /// element at its rating and reports every stage on, leaving a real shortfall.
    #[test]
    fn fine_timestep_backup_saturates_at_its_rated_capacity() {
        const BACKUP_W: f64 = 4_000.0;
        const REQUEST_W: f64 = 12_000.0;

        let cfg = ideal_er_ashp_config(BACKUP_W, 0.0, 2, None);
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 60);
            e.weather.outdoor_temp_c = 7.0;
            e.weather.outdoor_humidity_ratio = 0.002;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
        eq.step(&env, Duration::from_secs(60), &mut make_ports())
            .unwrap();

        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (er_w - BACKUP_W).abs() < 1e-6,
            "60 s ER must clamp to its {BACKUP_W:.0} W rating at saturation, got {er_w:.1} W"
        );
        assert_eq!(eq.telemetry().get(tk::ER_STAGES_ON), Some(2.0));
        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        assert!(hp_w > 0.0);
        assert!(
            hp_w + er_w + fan_w < REQUEST_W,
            "a request beyond combined capacity must leave a real shortfall, got {:.1} W",
            hp_w + er_w + fan_w
        );
    }

    /// When HP capacity plus fan heat already covers the request, ER stays off and
    /// reports zero stages even though the request exceeded the HP rating and so
    /// called for backup.
    #[test]
    fn ideal_hp_and_er_leave_er_off_when_hp_and_fan_cover_the_request() {
        const REQUEST_W: f64 = 6_100.0;

        let cfg = ideal_er_ashp_config(4_000.0, 300.0, 1, None);
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 7.0;
            e.weather.outdoor_humidity_ratio = 0.002;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::HeatingHPAndER,
            "the request still exceeds the HP rating, so backup is called"
        );
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(f64::NAN);
        assert!(
            er_w.abs() < 1e-6,
            "ER must stay off when HP plus fan cover the request, got {er_w:.1} W"
        );
        assert_eq!(eq.telemetry().get(tk::ER_STAGES_ON), Some(0.0));
    }

    /// With the compressor off, the step reports a neutral part-load factor and
    /// zero compressor runtime instead of applying cycling degradation to a
    /// machine that is not running. The single-speed ASHP's Cd = 0.25 makes the
    /// neutral PLF distinguishable from the compressor-on cycling factor.
    #[test]
    fn er_only_step_reports_neutral_part_load_factor_and_zero_runtime() {
        const REQUEST_W: f64 = 3_000.0;

        let cfg = ideal_er_ashp_config(4_000.0, 0.0, 1, None);
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = -20.0;
            e
        };
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        assert_eq!(
            eq.telemetry().get(tk::PART_LOAD_FACTOR),
            Some(1.0),
            "a compressor-off step must report a neutral part-load factor"
        );
        assert_eq!(
            eq.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "a compressor-off step must report zero compressor runtime"
        );
        assert!(
            eq.core_output().performance.cop.is_none(),
            "a compressor-off step has no COP to report"
        );
    }

    /// The minimum-stage report follows one uniform formula for every valid stage
    /// count: the element fills the residual continuously and reports
    /// `ceil(residual / (backup / er_stages))`, clamped to `[1, er_stages]`.
    #[test]
    fn ideal_er_stage_report_follows_the_uniform_stage_formula() {
        const BACKUP_W: f64 = 8_000.0;
        const REQUEST_W: f64 = 5_000.0;

        // HP locked out at -20 C (below the default -17.78 C lockout), fan off, so
        // the residual is the whole request. ceil(5000 / (8000 / er_stages)) is
        // 1, 2, 2, 3 for er_stages 1..=4.
        for (er_stages, expected_stages) in [(1u8, 1.0), (2, 2.0), (3, 2.0), (4, 3.0)] {
            let cfg = ideal_er_ashp_config(BACKUP_W, 0.0, er_stages, None);
            let mut eq = ASHPHeater::new(cfg.clone());
            let env = {
                let mut e = make_env(18.0, 900);
                e.weather.outdoor_temp_c = -20.0;
                e
            };
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: REQUEST_W,
                degraded: false,
            })
            .unwrap();
            assert_eq!(
                eq.update_control(&env),
                OperatingMode::HeatingER,
                "er_stages={er_stages}: the compressor is locked out at -20 C"
            );
            eq.step(&env, Duration::from_secs(900), &mut make_ports())
                .unwrap();

            let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
            assert!(
                (er_w - REQUEST_W).abs() < 1e-6,
                "er_stages={er_stages}: continuous fill must be the whole {REQUEST_W:.0} W \
                 residual, got {er_w:.1} W"
            );
            let stages = eq.telemetry().get(tk::ER_STAGES_ON).unwrap_or(-1.0);
            assert!(
                (stages - expected_stages).abs() < 1e-6,
                "er_stages={er_stages}: expected {expected_stages} stages on, got {stages}"
            );
        }
    }

    /// A coarse 900 s cold-climate ASHP step with a 33.4 kW backup element must
    /// modulate continuously instead of firing the full element whenever any
    /// residual exists (the 33.4 kW / 0 kW square wave this branch replaces).
    #[test]
    fn coarse_cold_climate_backup_modulates_without_full_rated_square_waves() {
        const BACKUP_W: f64 = 33_400.0;
        const FAN_W: f64 = 300.0;

        let cfg = ideal_er_ashp_config(BACKUP_W, FAN_W, 1, None);
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = -20.0;
            e
        };
        eq.init(&cfg, &env).unwrap();

        for request_w in [
            2_000.0, 5_000.0, 9_000.0, 14_000.0, 20_000.0, 26_000.0, 30_000.0,
        ] {
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            assert_eq!(
                eq.update_control(&env),
                OperatingMode::HeatingER,
                "request {request_w:.0} W"
            );
            eq.step(&env, Duration::from_secs(900), &mut make_ports())
                .unwrap();

            let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
            let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
            let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
            assert!(hp_w.abs() < 1e-6, "the compressor is locked out at -20 C");
            assert!(
                (er_w - (request_w - fan_w)).abs() < 1e-6,
                "request {request_w:.0} W: ER must fill the residual after fan heat \
                 ({:.1} W), got {er_w:.1} W",
                request_w - fan_w
            );
            assert!(
                (hp_w + er_w + fan_w - request_w).abs() < 1e-6,
                "request {request_w:.0} W: gross output must land on the request, got {:.1} W",
                hp_w + er_w + fan_w
            );
            assert!(
                er_w < BACKUP_W - 1.0,
                "request {request_w:.0} W: ER must modulate below the {BACKUP_W:.0} W \
                 rating, got {er_w:.1} W (a full-rated square wave would be {BACKUP_W:.0} W)"
            );
            assert_eq!(eq.telemetry().get(tk::ER_STAGES_ON), Some(1.0));
        }

        // Beyond the element rating the request saturates: the element clamps to
        // full rated and the remainder is real unmet load.
        let saturated_w = BACKUP_W + 6_000.0;
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: saturated_w,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();
        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (er_w - BACKUP_W).abs() < 1e-6,
            "at saturation ER must clamp to {BACKUP_W:.0} W, got {er_w:.1} W"
        );
        assert_eq!(eq.telemetry().get(tk::ER_STAGES_ON), Some(1.0));
    }

    /// Build a heater config with the given speed count and biquadratic coeff JSON.
    /// Coefficients are non-identity to bypass default-curve substitution.
    fn multi_speed_heater_config(
        n_speeds: u8,
        capacities_w: Vec<f64>,
        biquadratic_json: &str,
    ) -> EquipmentConfig {
        use crate::{HeatPumpCommonConfig, HeatPumpHeaterConfig};
        let mut cfg = EquipmentConfig::from_typed(
            "HP Heater".to_string(),
            "ASHP Heater".to_string(),
            HeatPumpHeaterConfig {
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    heating_capacity_w: Some(*capacities_w.last().unwrap_or(&8_000.0)),
                    heating_eir: Some(0.33),
                    stage_heating_capacities_w: Some(capacities_w),
                    stage_heating_eirs: None,
                    backup_capacity_w: Some(0.0),
                    number_of_speeds: n_speeds,
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    hysteresis_c: Some(1.0),
                    min_compressor_fraction: None,
                    er_stages: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            biquadratic_json.to_string().into(),
        );
        cfg
    }

    #[test]
    fn init_rejects_partial_per_stage_biquadratic_curves() {
        let cfg = multi_speed_heater_config(
            4,
            vec![2_000.0, 4_000.0, 6_000.0, 8_000.0],
            "[[0.8,0,0,0,0,0],[1.2,0,0,0,0,0],[0.9,0,0,0,0,0],[1.1,0,0,0,0,0]]",
        );
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = make_env(19.0, 60);
        let result = eq.init(&cfg, &env);
        assert!(
            result.is_err(),
            "4 speeds with 4 coeffs (2 pairs) must be rejected"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("cap+EIR pair"),
            "error must describe cap+EIR pairs; got: {err}"
        );
    }

    #[test]
    fn init_accepts_shared_biquadratic_pair_for_multi_speed() {
        let cfg = multi_speed_heater_config(
            4,
            vec![2_000.0, 4_000.0, 6_000.0, 8_000.0],
            "[[0.9,0,0,0,0,0],[1.1,0,0,0,0,0]]",
        );
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = make_env(19.0, 60);
        eq.init(&cfg, &env).unwrap();
    }

    #[test]
    fn init_accepts_full_per_stage_biquadratic_curves() {
        let cfg = multi_speed_heater_config(
            4,
            vec![2_000.0, 4_000.0, 6_000.0, 8_000.0],
            "[[0.8,0,0,0,0,0],[1.2,0,0,0,0,0],\
              [0.7,0,0,0,0,0],[1.3,0,0,0,0,0],\
              [0.6,0,0,0,0,0],[1.4,0,0,0,0,0],\
              [0.5,0,0,0,0,0],[1.5,0,0,0,0,0]]",
        );
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = make_env(19.0, 60);
        eq.init(&cfg, &env).unwrap();
    }

    #[test]
    fn four_speed_heat_pump_above_rated_load_has_reasonable_cop() {
        let cfg = multi_speed_heater_config(
            4,
            vec![2_000.0, 4_000.0, 6_000.0, 8_000.0],
            "[[0.8,0,0,0,0,0],[1.2,0,0,0,0,0],\
              [0.7,0,0,0,0,0],[1.3,0,0,0,0,0],\
              [0.6,0,0,0,0,0],[1.4,0,0,0,0,0],\
              [0.5,0,0,0,0,0],[1.5,0,0,0,0,0]]",
        );
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = make_env(18.0, 60);
        eq.init(&cfg, &env).unwrap();

        eq.update_control(&env);

        eq.core.hvac.runtime.last_speed_index = 3;
        eq.core.hvac.runtime.last_speed_frac = 0.5;
        eq.core.hvac.runtime.duty_cycle = 1.0;
        eq.core.operating_mode = OperatingMode::HeatingHP;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let cop = eq.telemetry().get(tk::COP).unwrap_or(0.0);
        assert!(
            cop > 0.1 && cop < 50.0,
            "COP must be physically reasonable; got {cop} for 4-speed HP at max stage with speed_frac=0.5"
        );
    }

    #[test]
    fn take_health_counts_reports_and_resets_curve_index_clamps() {
        let mut core = ASHPHeater::new(heater_config()).core;
        core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let _ = core.hvac.evaluate_biquadratic(4, 20.0, 30.0);
        let counts = Equipment::take_health_counts(&mut core);
        assert_eq!(
            counts.curve_index_clamps, 1,
            "one out-of-bounds evaluation → one clamp"
        );
        assert_eq!(
            Equipment::take_health_counts(&mut core).curve_index_clamps,
            0,
            "take resets the counters"
        );
    }

    #[test]
    fn delegate_equipment_forwards_take_health_counts_to_core() {
        let mut eq = ASHPHeater::new(heater_config());
        eq.core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let _ = eq.core.hvac.evaluate_biquadratic(4, 20.0, 30.0);
        assert_eq!(
            Equipment::take_health_counts(&mut eq).curve_index_clamps,
            1,
            "the wrapper must forward take_health_counts to the heater core"
        );
    }

    /// A late ideal request outside the committing control pass must advance
    /// the compressor availability hysteresis before selecting the staging:
    /// otherwise a unit whose previous step left the compressor locked out
    /// stays locked out after the outdoor air is back above the lockout.
    #[test]
    fn refresh_ideal_capacity_staging_advances_hp_availability_hysteresis() {
        let cfg = variable_speed_heating_config_with(|typed| {
            typed.hp_lockout_temp_c = Some(0.0);
        });
        let mut init_env = make_env(22.0, 900);
        init_env.weather.outdoor_temp_c = -1.0;
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &init_env).unwrap();
        assert!(
            !eq.core.hp_available,
            "init below lockout leaves the HP unavailable"
        );

        let env = {
            let mut e = make_env(22.0, 900);
            e.weather.outdoor_temp_c = 0.25;
            e
        };
        // The committing pass runs without an ideal request while the zone is
        // in the deadband, so it returns before the availability update.
        let _ = eq.update_control(&env);
        assert!(
            !eq.core.hp_available,
            "a no-call committing pass leaves the availability hysteresis untouched"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert!(
            eq.core.hp_available,
            "a late ideal request above the lockout must release the HP availability hysteresis"
        );
        assert_eq!(
            eq.core.operating_mode,
            OperatingMode::HeatingHP,
            "the released compressor availability stages the request on the HP"
        );

        // A repeated refresh in the same step must leave the hysteresis and
        // staging unchanged.
        let mode = eq.core.operating_mode;
        let bracket = (
            eq.core.hvac.runtime.last_speed_index,
            eq.core.hvac.runtime.last_speed_frac,
            eq.core.hvac.runtime.duty_cycle,
        );
        eq.refresh_ideal_capacity_staging(&env);
        assert!(eq.core.hp_available, "availability refresh is idempotent");
        assert_eq!(eq.core.operating_mode, mode);
        assert_eq!(
            (
                eq.core.hvac.runtime.last_speed_index,
                eq.core.hvac.runtime.last_speed_frac,
                eq.core.hvac.runtime.duty_cycle,
            ),
            bracket
        );
    }

    /// Reconciliation updates supplemental-resistance demand in both
    /// directions without advancing the lockout clocks or previous-step memory.
    #[test]
    fn refresh_ideal_capacity_staging_updates_supplemental_heat_demand() {
        let cfg = variable_speed_heating_config_with(|typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.er_lockout_temp_c = Some(100.0);
            typed.er_hard_lockout_time_s = Some(0.0);
        });
        let mut env = make_env(18.0, 900);
        env.weather.outdoor_temp_c = 0.0;
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        let lockout_state = (
            eq.core.er_lockout_remaining_s,
            eq.core.soft_lockout_elapsed_s,
            eq.core.prev_base_setpoint,
            eq.core.prev_zone_temp_c,
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 40_000.0,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.core.operating_mode,
            OperatingMode::HeatingHPAndER,
            "a revised request above available heat-pump capacity must engage ER"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.core.operating_mode,
            OperatingMode::HeatingHP,
            "a revised request within heat-pump capacity must release ER"
        );
        assert_eq!(
            (
                eq.core.er_lockout_remaining_s,
                eq.core.soft_lockout_elapsed_s,
                eq.core.prev_base_setpoint,
                eq.core.prev_zone_temp_c,
            ),
            lockout_state,
            "refresh must not advance lockout clocks or previous-step memory"
        );
    }

    /// A rare post-dispatch reconciliation re-brackets the variable-speed
    /// request from the updated `ideal_capacity_w` without advancing the ER
    /// lockout clocks or the previous-step memory.
    #[test]
    fn refresh_ideal_capacity_staging_rebrackets_without_advancing_lockout_clocks() {
        let cfg = variable_speed_heating_config();
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);

        // Arm the lockout clocks and previous-step memory after the commit, as
        // an intervening actor reconciliation would find them.
        eq.core.er_lockout_remaining_s = 500.0;
        eq.core.soft_lockout_elapsed_s = 200.0;
        eq.core.er_soft_lockout = true;
        eq.core.prev_base_setpoint = 21.0;
        eq.core.prev_zone_temp_c = 18.5;
        let clocks = (
            eq.core.er_lockout_remaining_s,
            eq.core.soft_lockout_elapsed_s,
            eq.core.prev_base_setpoint,
            eq.core.prev_zone_temp_c,
        );
        let bracket_before = (
            eq.core.hvac.runtime.last_speed_index,
            eq.core.hvac.runtime.last_speed_frac,
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 9_000.0,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);

        assert_eq!(
            (
                eq.core.er_lockout_remaining_s,
                eq.core.soft_lockout_elapsed_s,
                eq.core.prev_base_setpoint,
                eq.core.prev_zone_temp_c,
            ),
            clocks,
            "refresh must leave the ER lockout clocks and previous-step memory unchanged"
        );
        let bracket_after = (
            eq.core.hvac.runtime.last_speed_index,
            eq.core.hvac.runtime.last_speed_frac,
        );
        assert_ne!(
            bracket_before, bracket_after,
            "refresh must re-bracket the variable-speed request from the updated capacity"
        );

        // A forced-off unit is a no-op: the bracket stays put.
        eq.core.hvac.control_forced_off = true;
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 2_000.0,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            (
                eq.core.hvac.runtime.last_speed_index,
                eq.core.hvac.runtime.last_speed_frac,
            ),
            bracket_after,
            "refresh must be a no-op on a forced-off unit"
        );
    }

    /// A single-speed heat pump with `dse` routed to a distinct duct zone, so
    /// the served zone receives `dse` of the gross output. `class` selects the
    /// equipment class, `hp_w` the rated heating capacity, `backup_w` the
    /// resistance element, and `fan_w` the rated indoor fan.
    fn ducted_ideal_heat_pump_config(
        class: &str,
        hp_w: f64,
        backup_w: f64,
        fan_w: f64,
        dse: f64,
    ) -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            format!("{class} ducted ideal"),
            class.to_string(),
            crate::HeatPumpHeaterConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    zone_id: Some(1),
                    heating_capacity_w: Some(hp_w),
                    heating_eir: Some(0.33),
                    backup_capacity_w: Some(backup_w),
                    backup_eir: Some(1.0),
                    number_of_speeds: 1,
                    fan_power_w: Some(fan_w),
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    hysteresis_c: Some(1.0),
                    duct: crate::DuctConfig {
                        dse_heat: Some(dse),
                        duct_zone_id: Some(2),
                        ..Default::default()
                    },
                    er_stages: 1,
                    ..Default::default()
                },
                er_lockout_temp_c: Some(10.0),
                max_oat_supplemental_c: Some(21.0),
                er_setpoint_offset_c: Some(3.0),
                defrost: DefrostConfig::default(),
                ..Default::default()
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
        cfg
    }

    /// A variable-speed heat pump with curve-corrected stages
    /// `[5000, 30000] W` and `backup_w` resistance.
    fn ducted_variable_speed_ideal_config(backup_w: f64) -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "VS HP ducted ideal".to_string(),
            "ASHP Heater".to_string(),
            crate::HeatPumpHeaterConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    zone_id: Some(1),
                    heating_eir: Some(0.33),
                    stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                    stage_heating_eirs: Some(vec![0.33, 0.33]),
                    backup_capacity_w: Some(backup_w),
                    backup_eir: Some(1.0),
                    number_of_speeds: 2,
                    is_mini_split: true,
                    fan_power_w: Some(0.0),
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    hysteresis_c: Some(1.0),
                    ..Default::default()
                },
                er_lockout_temp_c: Some(100.0),
                max_oat_supplemental_c: Some(21.0),
                er_setpoint_offset_c: Some(3.0),
                defrost: DefrostConfig::default(),
                ..Default::default()
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0],[3,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
        cfg
    }

    /// The mini-split init path pins `duct_dse` to 1.0 (mini-splits are modeled
    /// ductless), so a ducted variable-speed heat pump configures its duct
    /// after init. Recomputes the zone fractions and thermal ports so the
    /// served zone receives `dse` of the gross output.
    fn apply_ducted_dse(eq: &mut ASHPHeater, dse: f64) {
        eq.core.hvac.config.duct_dse = dse;
        eq.core.hvac.config.duct_zone_id = Some(ZoneId(2));
        eq.core.hvac.update_zone_heat_fractions().unwrap();
        eq.core
            .hvac
            .rebuild_thermal_ports(&mut eq.core.ports, false);
    }

    /// The sensible heat the step delivered to the served zone (`ZoneId(1)`).
    fn served_zone_w(ports: &PortSlots) -> f64 {
        ports
            .thermal
            .iter()
            .find(|thermal| thermal.zone == ZoneId(1))
            .map(|thermal| thermal.sensible_gain_w)
            .unwrap_or(0.0)
    }

    /// A ducted single-speed heat pump inverts the post-DSE ideal request
    /// before sizing the coil, so the served zone receives the solved watts
    /// and the part-load ratio follows the pre-DSE demand.
    #[test]
    fn ducted_single_speed_ideal_capacity_scales_delivery_and_plr() {
        const HP_W: f64 = 8_000.0;
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 4_000.0;
        let cfg = ducted_ideal_heat_pump_config("ASHP Heater", HP_W, 0.0, 0.0, DSE);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let gross_w = REQUEST_W / DSE;
        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(0.0);
        assert!(
            (hp_w - gross_w).abs() < 1e-6,
            "the ducted coil must deliver the pre-DSE {gross_w:.1} W, got {hp_w:.1} W"
        );
        assert!(
            (plr - gross_w / HP_W).abs() < 1e-9,
            "the part-load ratio must follow the pre-DSE demand ({:.4}), got {plr:.4}",
            gross_w / HP_W
        );
        assert!(
            (served_zone_w(&ports) - REQUEST_W).abs() < 1e-6,
            "the served zone must receive the solved {REQUEST_W:.1} W, got {:.1} W",
            served_zone_w(&ports)
        );
    }

    /// A unity-DSE heat pump is unchanged by the inversion: the delivered coil
    /// capacity is bit-identical to the post-DSE request.
    #[test]
    fn unity_dse_ideal_capacity_matches_the_post_dse_request_bit_for_bit() {
        const HP_W: f64 = 8_000.0;
        const REQUEST_W: f64 = 4_000.0;
        let cfg = ducted_ideal_heat_pump_config("ASHP Heater", HP_W, 0.0, 0.0, 1.0);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(f64::NAN);
        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(f64::NAN);
        assert_eq!(
            hp_w.to_bits(),
            REQUEST_W.to_bits(),
            "a unity-DSE unit must deliver the request bit-for-bit, got {hp_w}"
        );
        assert_eq!(plr, 0.5, "the unity-DSE part-load ratio is request / rated");
        assert_eq!(served_zone_w(&ports), REQUEST_W);
    }

    /// With `hp_cap * dse < request < hp_cap`, the ducted inversion pushes the
    /// pre-DSE demand above the compressor, so backup engages and the served
    /// zone still receives the solved request. The interlock predicate agrees
    /// with the committing pass.
    #[test]
    fn ducted_ideal_backup_engages_between_dse_scaled_and_full_heat_pump_capacity() {
        const HP_W: f64 = 6_000.0;
        const BACKUP_W: f64 = 4_000.0;
        const FAN_W: f64 = 300.0;
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 5_500.0;
        // 6000 * 0.8 = 4800 < 5500 < 6000: the post-DSE request sits in the
        // band the direct inversion must resolve.
        const { assert!(HP_W * DSE < REQUEST_W && REQUEST_W < HP_W) };

        let cfg = ducted_ideal_heat_pump_config("ASHP Heater", HP_W, BACKUP_W, FAN_W, DSE);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::HeatingHPAndER,
            "a ducted request above the DSE-scaled compressor must engage backup"
        );
        assert!(
            eq.preview_hvac_call(&env),
            "the prepared preview must agree with the committing pass"
        );
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let gross_w = REQUEST_W / DSE;
        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        assert!(
            er_w > 0.0,
            "backup must carry the residual above the compressor, got {er_w:.1} W"
        );
        assert!(
            (hp_w + er_w + fan_w - gross_w).abs() < 1e-6,
            "hp + er + fan must land on the pre-DSE {gross_w:.1} W, got {:.1} W",
            hp_w + er_w + fan_w
        );
        assert!(
            (served_zone_w(&ports) - REQUEST_W).abs() < 1e-6,
            "the served zone must receive the solved {REQUEST_W:.1} W, got {:.1} W",
            served_zone_w(&ports)
        );
        assert!(
            eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W),
            "the interlock predicate must agree with the committing pass"
        );
    }

    /// With the compressor fully curtailed, only backup delivers. The ordinary
    /// delivery predicates must invert the request before deciding whether its
    /// residual calls for backup, then agree with the heat the step commits.
    #[test]
    fn ducted_ideal_delivery_predicates_use_the_backup_residual_when_curtailed() {
        const HP_W: f64 = 6_000.0;
        const FAN_W: f64 = 300.0;
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 5_500.0;
        let cfg = ducted_ideal_heat_pump_config("ASHP Heater", HP_W, 4_000.0, FAN_W, DSE);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        })
        .unwrap();
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();

        assert!(
            eq.preview_hvac_call(&env),
            "the armed preview must recognize the pre-DSE backup residual"
        );
        assert!(
            eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W),
            "the solved-request predicate must recognize the pre-DSE backup residual"
        );
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let residual_w = REQUEST_W / DSE - HP_W - FAN_W;
        assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::FAN_KW), Some(0.0));
        assert!(
            (eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(f64::NAN) - residual_w).abs() < 1e-9,
            "backup must carry the unscaled pre-DSE residual {residual_w} W"
        );
        assert!(
            (served_zone_w(&ports) - residual_w * DSE).abs() < 1e-9,
            "the served zone must receive the backup residual after DSE, got {} W",
            served_zone_w(&ports)
        );
    }

    /// With the compressor locked out, the ducted inversion sizes the backup
    /// element from the pre-DSE demand so the served zone still receives the
    /// solved request.
    #[test]
    fn ducted_ideal_er_only_delivers_the_post_dse_request() {
        const BACKUP_W: f64 = 4_000.0;
        const FAN_W: f64 = 300.0;
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 2_000.0;
        let cfg = ducted_ideal_heat_pump_config("ASHP Heater", 6_000.0, BACKUP_W, FAN_W, DSE);
        let mut env = make_env(18.0, 900);
        env.weather.outdoor_temp_c = -20.0;
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let gross_w = REQUEST_W / DSE;
        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
        assert!(hp_w.abs() < 1e-6, "the compressor is locked out at -20 C");
        assert!(
            (hp_w + er_w + fan_w - gross_w).abs() < 1e-6,
            "hp + er + fan must land on the pre-DSE {gross_w:.1} W, got {:.1} W",
            hp_w + er_w + fan_w
        );
        assert!(
            (served_zone_w(&ports) - REQUEST_W).abs() < 1e-6,
            "the served zone must receive the solved {REQUEST_W:.1} W, got {:.1} W",
            served_zone_w(&ports)
        );
    }

    /// ER-only preview and delivery predicates use the same inverted residual
    /// as the step when a power limit sheds backup. This holds for both the
    /// ordinary lockout path and a forced ER call.
    #[test]
    fn ducted_er_only_delivery_predicates_share_the_power_limit_shed() {
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 2_000.0;
        const POWER_LIMIT_W: f64 = 2_200.0;
        for forced in [false, true] {
            let cfg = ducted_ideal_heat_pump_config("ASHP Heater", 6_000.0, 4_000.0, 0.0, DSE);
            let mut env = make_env(18.0, 900);
            env.weather.outdoor_temp_c = -20.0;
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w: POWER_LIMIT_W,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
            if forced {
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::HeatingER,
                })
                .unwrap();
            }
            eq.prepare_control(&env);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: REQUEST_W,
                degraded: false,
            })
            .unwrap();

            assert!(
                !eq.preview_hvac_call(&env),
                "forced={forced}: the 2500 W pre-DSE residual exceeds the 2200 W limit"
            );
            assert!(
                !eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W),
                "forced={forced}: the solved-request predicate must predict the backup shed"
            );
            assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
            assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
            assert_eq!(eq.telemetry().get(tk::FAN_KW), Some(0.0));
            assert_eq!(served_zone_w(&ports), 0.0, "forced={forced}");
        }
    }

    /// The variable-speed bracket is selected against the pre-DSE demand, and
    /// the ideal delivery lands on that demand so the served zone receives the
    /// solved request.
    #[test]
    fn ducted_variable_speed_ideal_heating_brackets_and_delivers_the_pre_dse_request() {
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 7_500.0;
        let cfg = ducted_variable_speed_ideal_config(0.0);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        apply_ducted_dse(&mut eq, DSE);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let gross_w = REQUEST_W / DSE;
        // Curve-corrected ladder [5000, 30000] W: gross 9375 W sits at
        // fraction (9375 - 5000) / (30000 - 5000) = 0.175 of stage 0.
        let index = eq.telemetry().get(tk::SPEED_INDEX).unwrap_or(-1.0);
        let frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap_or(-1.0);
        assert!(
            index == 0.0 && (frac - 0.175).abs() < 1e-12,
            "the pre-DSE request must bracket at stage 0 fraction 0.175; \
             got index {index}, fraction {frac}"
        );
        let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (hp_w - gross_w).abs() < 1e-6,
            "the ducted coil must deliver the pre-DSE {gross_w:.1} W, got {hp_w:.1} W"
        );
        assert!(
            (served_zone_w(&ports) - REQUEST_W).abs() < 1e-6,
            "the served zone must receive the solved {REQUEST_W:.1} W, got {:.1} W",
            served_zone_w(&ports)
        );
    }

    /// A variable-speed request below the raw top-stage rating can invert above
    /// it. With the compressor curtailed, the predicates and step must agree
    /// that only the pre-DSE residual's backup heat is deliverable.
    #[test]
    fn ducted_variable_speed_delivery_predicates_use_the_backup_residual_when_curtailed() {
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 25_000.0;
        const TOP_STAGE_W: f64 = 30_000.0;
        let cfg = ducted_variable_speed_ideal_config(4_000.0);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        apply_ducted_dse(&mut eq, DSE);
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        })
        .unwrap();
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();

        assert!(eq.preview_hvac_call(&env));
        assert!(eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W));
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let residual_w = REQUEST_W / DSE - TOP_STAGE_W;
        assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::FAN_KW), Some(0.0));
        assert!(
            (eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(f64::NAN) - residual_w).abs() < 1e-9,
            "backup must carry the residual above the pre-DSE top stage"
        );
        assert!(
            (served_zone_w(&ports) - residual_w * DSE).abs() < 1e-9,
            "the served zone must receive the backup residual after DSE, got {} W",
            served_zone_w(&ports)
        );
    }

    /// A post-dispatch reconciliation re-brackets the variable-speed request
    /// and re-evaluates backup from the inverted demand under a sub-unity DSE.
    #[test]
    fn ducted_refresh_ideal_capacity_staging_rebrackets_and_engages_backup() {
        const DSE: f64 = 0.8;
        let cfg = ducted_variable_speed_ideal_config(4_000.0);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        apply_ducted_dse(&mut eq, DSE);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        let bracket_before = (
            eq.core.hvac.runtime.last_speed_index,
            eq.core.hvac.runtime.last_speed_frac,
        );

        // 25000 post-DSE inverts to 31250 pre-DSE, above the 30000 W top stage.
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 25_000.0,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.core.operating_mode,
            OperatingMode::HeatingHPAndER,
            "a post-DSE request above the DSE-scaled top stage must engage backup on refresh"
        );
        assert_ne!(
            (
                eq.core.hvac.runtime.last_speed_index,
                eq.core.hvac.runtime.last_speed_frac,
            ),
            bracket_before,
            "refresh must re-bracket the variable-speed request from the inverted demand"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.core.operating_mode,
            OperatingMode::HeatingHP,
            "a request within the DSE-scaled top stage must release backup on refresh"
        );
    }

    /// A zero-DSE unit holds off through the reconciliation path as well: a
    /// positive post-DSE request routes nothing to the served zone.
    #[test]
    fn ducted_refresh_ideal_capacity_staging_holds_off_at_zero_dse() {
        let cfg = ducted_variable_speed_ideal_config(4_000.0);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        apply_ducted_dse(&mut eq, 0.0);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 20_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Off);
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.core.operating_mode,
            OperatingMode::Off,
            "a zero-DSE unit must stay off through refresh"
        );
        assert_eq!(eq.core.hvac.runtime.duty_cycle, 0.0);
    }

    /// Zero, wrong-sign, and sub-epsilon positive requests hold every active
    /// heating component off. The sub-epsilon case uses a small DSE so an
    /// unguarded division would inflate the noise past `f64::EPSILON`.
    #[test]
    fn ducted_ideal_holds_off_zero_wrong_sign_and_sub_epsilon_requests() {
        for (label, request_w, dse) in [
            ("zero", 0.0, 0.8),
            ("wrong sign", -1_000.0, 0.8),
            (
                "sub-epsilon positive noise at small DSE",
                f64::EPSILON / 2.0,
                1e-8,
            ),
        ] {
            let cfg = ducted_ideal_heat_pump_config("ASHP Heater", 6_000.0, 4_000.0, 300.0, dse);
            let env = make_env(18.0, 900);
            let mut eq = ASHPHeater::new(cfg.clone());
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
                tk::HP_CAPACITY_W,
                tk::ER_CAPACITY_W,
                tk::FAN_KW,
                tk::THERMAL_OUTPUT_W,
            ] {
                let value = eq.telemetry().get(key).unwrap_or(f64::NAN);
                assert!(
                    value.abs() < 1e-9,
                    "{label}: {key} must hold off, got {value}"
                );
            }
        }
    }

    /// A zero effective DSE fails every output closed: no compressor, backup,
    /// fan, or loop-pump draw, and the interlock predicates refuse delivery.
    /// A unity-DSE ground-source twin shows the pump is otherwise live.
    #[test]
    fn ducted_ideal_zero_dse_fails_closed_across_heat_pump_backup_fan_and_pump() {
        let cfg = ducted_ideal_heat_pump_config("ASHP Heater", 6_000.0, 4_000.0, 300.0, 0.0);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Off);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        for key in [
            tk::HP_CAPACITY_W,
            tk::ER_CAPACITY_W,
            tk::FAN_KW,
            tk::THERMAL_OUTPUT_W,
            tk::PUMP_POWER_KW,
        ] {
            assert_eq!(
                eq.telemetry().get(key).unwrap_or(f64::NAN),
                0.0,
                "a zero-DSE unit must hold {key} at zero"
            );
        }
        assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 4_000.0));
        assert!(!eq.preview_hvac_call(&env));

        // The ground-loop pump is live with a served unity-DSE call, so its
        // zero reading under zero DSE is a real hold-off, not a dormant path.
        let served_cfg = ducted_ideal_heat_pump_config("GSHP Heater", 6_000.0, 0.0, 0.0, 1.0);
        let mut served = GshpHeater::new(served_cfg.clone());
        served.init(&served_cfg, &env).unwrap();
        served
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 4_000.0,
                degraded: false,
            })
            .unwrap();
        assert_eq!(served.update_control(&env), OperatingMode::HeatingHP);
        let mut served_ports = PortSlots::from_declarations(served.ports());
        served
            .step(&env, Duration::from_secs(900), &mut served_ports)
            .unwrap();
        assert!(
            served.telemetry().get(tk::PUMP_POWER_KW).unwrap_or(0.0) > 0.0,
            "the GSHP loop pump must run with a served call"
        );

        let zero_cfg = ducted_ideal_heat_pump_config("GSHP Heater", 6_000.0, 0.0, 0.0, 0.0);
        let mut zero = GshpHeater::new(zero_cfg.clone());
        zero.init(&zero_cfg, &env).unwrap();
        zero.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(zero.update_control(&env), OperatingMode::Off);
        let mut zero_ports = PortSlots::from_declarations(zero.ports());
        zero.step(&env, Duration::from_secs(900), &mut zero_ports)
            .unwrap();
        assert_eq!(
            zero.telemetry().get(tk::PUMP_POWER_KW).unwrap_or(f64::NAN),
            0.0,
            "a zero-DSE ground-source unit must stop its loop pump"
        );
        assert_eq!(
            zero.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(f64::NAN),
            0.0
        );
    }

    /// The forced-mode delivery predicate resolves its backup residual from the
    /// pre-DSE request, so it agrees with the committing pass when the post-DSE
    /// request sits between the DSE-scaled and full compressor capacity.
    #[test]
    fn ducted_ideal_forced_delivery_predicate_uses_the_pre_dse_request() {
        const DSE: f64 = 0.8;
        const REQUEST_W: f64 = 5_500.0;
        let cfg = ducted_ideal_heat_pump_config("ASHP Heater", 6_000.0, 4_000.0, 300.0, DSE);
        let env = make_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        // The compressor carries no load fraction, so the predicate must fall
        // through to the backup residual and invert the request before it.
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        })
        .unwrap();
        eq.update_control(&env);
        assert!(
            eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W),
            "the forced-mode interlock must resolve the pre-DSE residual above the compressor"
        );
    }

    /// The observation vocabulary's `aux_strip_frac` reads the strip
    /// heater's delivered power and rating through this hook: electric
    /// backup reports `(delivered_w, rated_w)`, the numerator fails closed
    /// to `NaN` before the first committed step and after a restore, and
    /// fuel-fired backup reports no strip.
    #[test]
    fn aux_strip_hook_reports_electric_backup_and_fails_closed_after_restore() {
        let cfg = heater_config_with_er();
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 0.0;
            e
        };
        eq.init(&cfg, &env).unwrap();
        let (delivered_w, rated_w) = eq
            .aux_strip_power_and_rating_w()
            .expect("the electric element is hardware");
        assert!(
            delivered_w.is_nan(),
            "no committed step yet: the numerator fails closed"
        );
        assert_eq!(
            rated_w, 4_000.0,
            "the rating is the element capacity times its EIR"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 8_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();
        let (delivered_w, rated_w) = eq
            .aux_strip_power_and_rating_w()
            .expect("the electric element is hardware");
        assert!(delivered_w > 0.0, "the strip delivered heat this step");
        assert_eq!(rated_w, 4_000.0);

        let blob = eq.save_state().unwrap();
        eq.load_state(&blob).unwrap();
        let (delivered_w, _) = eq
            .aux_strip_power_and_rating_w()
            .expect("the electric element is hardware");
        assert!(
            delivered_w.is_nan(),
            "a restored unit has no committed step reading"
        );

        // A fuel-fired backup is not a strip: the hook reports nothing.
        let fuel_cfg = ideal_er_ashp_config(4_000.0, 0.0, 1, Some(FuelType::Gas));
        let mut fuel_eq = ASHPHeater::new(fuel_cfg.clone());
        fuel_eq.init(&fuel_cfg, &env).unwrap();
        assert!(
            fuel_eq.aux_strip_power_and_rating_w().is_none(),
            "fuel-fired backup reports no electric strip"
        );
    }

    #[test]
    fn init_preserves_configured_lockout_backup_and_compressor_fraction_telemetry() {
        let mut cfg = EquipmentConfig::from_typed(
            "HP Lockout Telemetry".to_string(),
            "ASHP Heater".to_string(),
            crate::HeatPumpHeaterConfig {
                reject_unknown_keys: crate::RejectUnknownKeys,
                common: crate::HeatPumpCommonConfig {
                    zone_id: Some(1),
                    heating_capacity_w: Some(8_000.0),
                    heating_eir: Some(0.33),
                    backup_capacity_w: Some(5_500.0),
                    backup_eir: Some(1.05),
                    number_of_speeds: 1,
                    min_compressor_fraction: Some(0.5),
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                hp_lockout_temp_c: Some(-7.0),
                er_lockout_temp_c: Some(2.5),
                max_oat_supplemental_c: Some(21.0),
                er_setpoint_offset_c: Some(2.0),
                er_hard_lockout_time_s: Some(1_200.0),
                er_soft_lockout_time_s: Some(1_800.0),
                heating_shr: None,
                capacity_ratio_at_17f: None,
                heating_capacity_retention_fraction: None,
                heating_capacity_retention_temp_c: None,
                defrost: DefrostConfig::default(),
                crankcase_capacity_curve_coeffs: None,
                crankcase_heater_threshold_c: None,
                crankcase_heater_w: None,
            },
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );

        let mut env = make_env(19.0, 900);
        env.weather.outdoor_temp_c = 0.0;

        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();

        let assert_configured_telemetry = |unit: &ASHPHeater, phase: &str| {
            let t = unit.telemetry();
            assert_eq!(
                t.get(tk::HP_LOCKOUT_TEMP_C),
                Some(-7.0),
                "{phase}: hp_lockout_temp_c telemetry must match configured value"
            );
            assert_eq!(
                t.get(tk::ER_LOCKOUT_TEMP_C),
                Some(2.5),
                "{phase}: er_lockout_temp_c telemetry must match configured value"
            );
            assert_eq!(
                t.get(tk::ER_SETPOINT_OFFSET_C),
                Some(2.0),
                "{phase}: er_setpoint_offset_c telemetry must match configured value"
            );
            assert_eq!(
                t.get(tk::ER_HARD_LOCKOUT_TIME_S),
                Some(1_200.0),
                "{phase}: er_hard_lockout_time_s telemetry must match configured value"
            );
            assert_eq!(
                t.get(tk::ER_SOFT_LOCKOUT_TIME_S),
                Some(1_800.0),
                "{phase}: er_soft_lockout_time_s telemetry must match configured value"
            );
            assert_eq!(
                t.get(tk::BACKUP_CAPACITY_W),
                Some(5_500.0),
                "{phase}: backup_capacity_w telemetry must match configured value"
            );
            assert_eq!(
                t.get(tk::BACKUP_EIR),
                Some(1.05),
                "{phase}: backup_eir telemetry must match configured value"
            );
            assert_eq!(
                t.get(tk::MIN_COMPRESSOR_FRACTION),
                Some(0.5),
                "{phase}: min_compressor_fraction telemetry must match configured value"
            );
        };

        assert_configured_telemetry(&eq, "after init");

        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();
        assert_configured_telemetry(&eq, "after step");
    }
}
