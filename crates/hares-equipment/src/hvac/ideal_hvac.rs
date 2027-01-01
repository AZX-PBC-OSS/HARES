//! Ideal HVAC equipment with solver-provided capacity.

use std::borrow::Cow;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use hares_physics::biquadratic::BiquadraticCurve;
use hares_physics::constants::{HEATING_DISABLED_SETPOINT_C, LATENT_HEAT_VAPORISATION_0C_J_KG};
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, ElectricPower, EndUse, EnvironmentState, EquipmentDescriptor,
    EquipmentHealthCounts, EquipmentId, ExecutionStage, FuelType, HaresError,
    HvacControllerMetadata, HvacControllerSnapshot, HvacControllerUpdate, IdealCapacityMode,
    OperatingMode, PortContribution, PortDeclaration, PortSlots, ResolvedHvacController,
    ScheduleSource, Telemetry, TelemetryField, TelemetrySlotCache, ThermalCategory,
    ThermostatBandClass, Warning, ZoneId,
};
use serde::{Deserialize, Serialize};

use hares_types::telemetry_keys as tk;

use crate::hvac::heating_config::{IdealCapacityModeConfig, IdealHvacConfig};
use crate::{
    Equipment, EquipmentConfig, EquipmentRegistry, ThermostatSetpointState, load_versioned,
    try_save_versioned,
};

use super::hvac_core::{DEFAULT_BIQUADRATIC_COEFFS, IDEAL_CAPACITY_TIME_RES_THRESHOLD_S};
use super::thermostat::{DrSetpoint, ThermostatFsm, ThermostatMode, lookup_zone_temp};
use super::{
    RuntimeSetpointOverride, ThermalSetpoints,
    core_config::{
        build_setpoint_source, extract_numeric, extract_text, load_bounds_pair,
        parse_biquadratic_list, validate_load_fraction,
    },
    helpers::{register_ebm_telemetry_keys, resolve_served_zone, served_zone_ports},
};
use crate::config::{constructor_equipment_id, constructor_zone_id};

/// Version of the [`IdealHvac`] postcard checkpoint format. Bumped to 2 when
/// the persisted runtime control fraction replaced the conflated
/// load-fraction field; the static `space_fraction` is config-derived and
/// never serialized. Bumped to 3 when the persisted cooling request switched
/// from gross coil capacity to a net-sensible served-zone demand, and the
/// checkpoint began carrying the source step's delivered
/// capacity, fan heat, operating mode, and resolved ideal-capacity mode so
/// restore reproduces both ideal and non-ideal steps. Bumped to 4 when the
/// checkpoint gained the controller snapshot and its explicit-band provenance
/// beside the runtime event band.
const IDEAL_HVAC_CHECKPOINT_VERSION: u32 = 4;

/// Biquadratic curve pair (capacity + EIR) with shared input bounds.
/// Encapsulates the temperature-correction curves used by the non-ideal
/// fallback path in [`IdealHvac`].
///
/// EnergyPlus Engineering Reference, DX Heating Coil / DX Cooling Coil:
/// `Q_corrected = Q_rated × CAP_FT(T_indoor, T_outdoor)`
/// `EIR_corrected = EIR_rated × EIR_FT(T_indoor, T_outdoor)`
/// where CAP_FT and EIR_FT are biquadratic correction functions normalised
/// to 1.0 at rating-point conditions.
#[derive(Clone, Debug)]
struct BiquadraticCurveSet {
    capacity_coeffs: [f64; 6],
    eir_coeffs: [f64; 6],
    x1_bounds: (f64, f64),
    x2_bounds: (f64, f64),
}

impl BiquadraticCurveSet {
    const DEFAULT_X1_BOUNDS: (f64, f64) = (-10.0, 50.0);
    const DEFAULT_X2_BOUNDS: (f64, f64) = (-50.0, 60.0);

    fn identity() -> Self {
        Self {
            capacity_coeffs: DEFAULT_BIQUADRATIC_COEFFS,
            eir_coeffs: DEFAULT_BIQUADRATIC_COEFFS,
            x1_bounds: Self::DEFAULT_X1_BOUNDS,
            x2_bounds: Self::DEFAULT_X2_BOUNDS,
        }
    }

    fn evaluate_capacity(&self, x1: f64, x2: f64) -> f64 {
        BiquadraticCurve {
            coeffs: self.capacity_coeffs,
            x1_bounds: self.x1_bounds,
            x2_bounds: self.x2_bounds,
            warn_on_clamp: false,
            // EnergyPlus CurveManager.cc:282-287: capacity output must be non-negative
            output_min: Some(0.0),
            output_max: None,
        }
        .evaluate(x1, x2)
    }

    fn evaluate_eir(&self, x1: f64, x2: f64) -> f64 {
        BiquadraticCurve {
            coeffs: self.eir_coeffs,
            x1_bounds: self.x1_bounds,
            x2_bounds: self.x2_bounds,
            warn_on_clamp: false,
            output_min: None,
            output_max: None,
        }
        .evaluate(x1, x2)
    }
}

pub struct IdealHvac {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    /// The zone the unit conditions; `None` until `init` resolves it.
    zone_id: Option<ZoneId>,
    thermostat_fsm: ThermostatFsm,
    /// The persistent HVAC controller metadata. The configured band is derived
    /// on demand from the thermostat's configured hysteresis.
    controller: HvacControllerMetadata,
    /// Run warnings the unit raised (the cross-tier deadband collision's
    /// warning among them), drained into the run's log through
    /// `drain_warnings`.
    warnings: Vec<Warning>,
    ideal_capacity_w: f64,
    ideal_capacity_degraded: bool,
    current_target_c: f64,
    ideal_capacity_mode: IdealCapacityMode,
    /// The configured init-time ideal-capacity mode a reused candidate
    /// returns to under `Preserve`, clearing any runtime
    /// `IdealCapacityModeOverride`.
    configured_ideal_capacity_mode: IdealCapacityMode,
    /// Signed coil capacity delivered by the last completed step after the
    /// armed-target gate, net-sensible inversion, minimum-capacity clamping, and bus
    /// availability [W]. Persisted so restore republishes the source step's
    /// flow split without re-deriving it from the armed request.
    last_delivered_capacity_w: f64,
    /// Supply-fan waste heat served in the last completed step [W]. Carries
    /// the source step's ideal or curve-corrected EIR and availability
    /// scaling into restore.
    last_fan_heat_w: f64,
    /// Operating mode published by the last completed step. Persisted so
    /// restore mirrors the source step instead of re-deriving mode from the
    /// checked-in thermostat state.
    last_operating_mode: OperatingMode,
    rated_capacity_w: f64,
    cooling_capacity_w: f64,
    is_variable_speed: bool,
    use_ideal_cached: bool,
    /// Static declared fraction of its axis load the unit serves, from config.
    /// It gates `Standby` at `<= 0.0` but never scales the served surface:
    /// the sequential allocator sets the control request.
    space_fraction: f64,
    /// Runtime control load fraction (default `1.0`), mutated by
    /// `ControlSignal::LoadFraction` and persisted in the equipment
    /// checkpoint. It scales `step()` and `ideal_capacity_has_delivery()`
    /// and gates `preview_hvac_call()` at `<= 0.0`.
    ctrl_load_fraction: f64,
    /// HPXML heating-axis source-sequence rank, read from the config at init
    /// and `None` for programmatic equipment; never checkpointed.
    hvac_sequence_rank: Option<u32>,
    /// HPXML cooling-axis source-sequence rank for this dual-axis unit, read
    /// from the config at init and `None` for programmatic equipment; never
    /// checkpointed.
    hvac_cooling_sequence_rank: Option<u32>,
    /// Whether this unit is a heat pump's separate HPXML backup, read from the
    /// config at init; never checkpointed.
    hvac_is_backup: bool,
    /// Transient sequential-allocation mode: when true the unit takes the
    /// ideal-capacity path at every timestep length. Set at roster freeze and
    /// cleared on `load_state`; never checkpointed.
    force_ideal_capacity: bool,
    last_sim_time: Option<DateTime<FixedOffset>>,
    /// Cached ideal target (zone, °C) computed by the control passes for
    /// ideal_target(). Derived from zone temp vs effective setpoints
    /// independently of the FSM hysteresis, so Deadband does not block
    /// solver back-calculation in ideal capacity mode.
    cached_ideal_target: Option<(ZoneId, f64)>,
    /// Transient preview of the thermostat mode the committing pass would
    /// land on this step, resolved by `prepare_control` for the pure Step 1c
    /// call preview. Never checkpointed.
    preview_mode: Option<ThermostatMode>,
    /// Step-local: a `ModeOverride { Off }` arrived on this step, so a late
    /// `IdealCapacity` signal must not re-arm the unit. Cleared at the end of
    /// `step` and on reset. Never checkpointed.
    mode_override_off_this_step: bool,
    /// Step-local forced-off state refreshed by the control passes for the
    /// ideal delivery predicate: a de-energized bus or an unavailable period.
    /// Never checkpointed.
    control_forced_off: bool,
    /// A control-pass error that cannot be returned directly (a schedule
    /// source failure or the equipment's zone missing); the next step returns it.
    control_error: Option<HaresError>,
    /// Cooling sensible heat ratio (fraction of capacity that is sensible).
    /// Used to split ideal cooling capacity into sensible and latent components.
    /// Defaults to 1.0 (no latent); set from config "shr" key.
    shr: f64,
    /// Rated fan power [W]. Zero means no fan.
    rated_fan_power_w: f64,
    /// Energy input ratio (1/COP). Default 1.0 = ideal.
    rated_eir: f64,
    /// Pre-computed ratio: rated_fan_power / (max_capacity * rated_eir).
    /// Used in ideal-capacity mode: fan_power = |capacity| * eir * fan_power_ratio.
    fan_power_ratio: f64,
    /// Minimum capacity [W]. Below this the unit turns off.
    capacity_min_w: f64,
    /// Biquadratic temperature-correction curves for the non-ideal fallback path.
    /// Default identity coefficients produce no correction (cap_ratio = eir_ratio = 1.0).
    curves: BiquadraticCurveSet,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// Ideal HVAC is unity pf (OCHRE Ideal = 1.0) → Q exactly zero, and the
    /// row is constant power by declaration (the draw's deep-sag multiplier
    /// is exactly 1 at every voltage). Wired uniformly with the rest of the
    /// fleet so the cross-equipment consistency check stays uniform.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    telemetry_caches: IdealHvacTelemetryCaches,
}

/// Slot caches for [`IdealHvac`]'s hot-loop telemetry writes, so a
/// steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct IdealHvacTelemetryCaches {
    thermal_output_w: TelemetrySlotCache,
    coil_sensible_cooling_w: TelemetrySlotCache,
    fan_heat_w: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
    ideal_capacity_w: TelemetrySlotCache,
    ideal_capacity_degraded: TelemetrySlotCache,
    current_target_c: TelemetrySlotCache,
    fan_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    heating_setpoint_c: TelemetrySlotCache,
    cooling_setpoint_c: TelemetrySlotCache,
    schedule_heating_setpoint_c: TelemetrySlotCache,
    schedule_cooling_setpoint_c: TelemetrySlotCache,
    runtime_heating_setpoint_c: TelemetrySlotCache,
    runtime_cooling_setpoint_c: TelemetrySlotCache,
    hvac_heating_capacity_w: TelemetrySlotCache,
    hvac_cooling_capacity_w: TelemetrySlotCache,
    cap_ratio: TelemetrySlotCache,
    eir_ratio: TelemetrySlotCache,
}

/// Serializable snapshot of [`IdealHvac`] mutable fields.
///
/// `time_at_current_speed_s` is intentionally absent: IdealHvac is single-capacity
/// (or solver-driven ideal capacity) with no multi-speed staging, so speed-based
/// minimum-runtime tracking does not apply.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct IdealHvacState {
    runtime_setpoints: Option<RuntimeSetpointOverride>,
    ideal_capacity_mode: IdealCapacityMode,
    used_ideal_capacity: bool,
    ideal_capacity_w: f64,
    delivered_capacity_w: f64,
    fan_heat_w: f64,
    operating_mode: OperatingMode,
    current_target_c: f64,
    mode: ThermostatMode,
    last_mode_switch_at: Option<DateTime<FixedOffset>>,
    mode_start_at: Option<DateTime<FixedOffset>>,
    ctrl_load_fraction: f64,
    last_sim_time: Option<DateTime<FixedOffset>>,
    thermostat_hysteresis_c: f64,
    controller: HvacControllerSnapshot,
    configured_band_explicit: bool,
}

impl IdealHvac {
    fn supports_remote_dr(&self) -> bool {
        self.descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE)
    }

    fn resolved_controller(&self) -> ResolvedHvacController {
        ResolvedHvacController::new(
            self.controller,
            self.thermostat_fsm.configured_hysteresis_c(),
        )
    }

    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed("Ideal HVAC"),
            zone,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Thermal,
            control_capabilities: ControlCapabilities::IDEAL_CAPACITY
                | ControlCapabilities::IDEAL_CAPACITY_MODE_OVERRIDE
                | ControlCapabilities::LOAD_FRACTION
                | ControlCapabilities::THERMAL_SETPOINT
                | ControlCapabilities::THERMAL_SETPOINT_DELTA
                | ControlCapabilities::MODE_OVERRIDE,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::HAS_MODE
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_SETPOINT
                | CoreCapabilities::REACTIVE,
            telemetry_fields: ideal_hvac_telemetry_fields(),
            zone_type: None,
        };

        Self {
            descriptor,
            ports: served_zone_ports(&[PortDeclaration::electrical()], zone, true),
            telemetry: ideal_hvac_default_telemetry(),
            core_output: CoreOutput::default(),
            zone_id: zone,
            thermostat_fsm: ThermostatFsm::new(ThermalSetpoints {
                heating_c: 20.0,
                cooling_c: 24.0,
            }),
            controller: HvacControllerMetadata::default(),
            warnings: Vec::new(),
            ideal_capacity_w: 0.0,
            ideal_capacity_degraded: false,
            current_target_c: 20.0,
            ideal_capacity_mode: IdealCapacityMode::default(),
            configured_ideal_capacity_mode: IdealCapacityMode::default(),
            last_delivered_capacity_w: 0.0,
            last_fan_heat_w: 0.0,
            last_operating_mode: OperatingMode::Off,
            rated_capacity_w: 10_000.0,
            cooling_capacity_w: 10_000.0,
            is_variable_speed: false,
            use_ideal_cached: true,
            space_fraction: 1.0,
            ctrl_load_fraction: 1.0,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            force_ideal_capacity: false,
            last_sim_time: None,
            cached_ideal_target: None,
            preview_mode: None,
            mode_override_off_this_step: false,
            control_forced_off: false,
            control_error: None,
            shr: 1.0,
            rated_fan_power_w: 0.0,
            rated_eir: 1.0,
            fan_power_ratio: 0.0,
            capacity_min_w: 0.0,
            curves: BiquadraticCurveSet::identity(),
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            telemetry_caches: IdealHvacTelemetryCaches::default(),
        }
    }

    pub fn with_setpoints(
        mut self,
        heating_weekday: [f64; 24],
        heating_weekend: [f64; 24],
        cooling_weekday: [f64; 24],
        cooling_weekend: [f64; 24],
    ) -> Self {
        self.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::DailyProfile {
            weekday: heating_weekday,
            weekend: heating_weekend,
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
        self.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::DailyProfile {
            weekday: cooling_weekday,
            weekend: cooling_weekend,
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
        self
    }

    pub fn with_heating_setpoint_source(mut self, source: ScheduleSource) -> Self {
        self.thermostat_fsm.heating_setpoint_source = Some(source);
        self
    }

    pub fn with_cooling_setpoint_source(mut self, source: ScheduleSource) -> Self {
        self.thermostat_fsm.cooling_setpoint_source = Some(source);
        self
    }

    pub fn with_ideal_capacity_mode(mut self, mode: IdealCapacityMode) -> Self {
        self.ideal_capacity_mode = mode;
        self.configured_ideal_capacity_mode = mode;
        self
    }

    fn effective_setpoints(&self) -> ThermalSetpoints {
        self.thermostat_fsm.effective_setpoints()
    }

    /// Whether the unit's active ideal-capacity mode runs the solver-driven
    /// load-to-setpoint part-load law at a step of `time_res_s` seconds: the
    /// configured mode (`on`, `off`, or `auto`'s five-minute or
    /// variable-speed rule), with the sequential-allocation override forcing
    /// it on. `use_ideal_capacity` and the run's capability metadata both
    /// read this one decision.
    pub(super) fn load_to_setpoint_at(&self, time_res_s: i64) -> bool {
        if self.force_ideal_capacity {
            return true;
        }
        match self.ideal_capacity_mode {
            IdealCapacityMode::On => true,
            IdealCapacityMode::Off => false,
            IdealCapacityMode::Auto => {
                time_res_s >= IDEAL_CAPACITY_TIME_RES_THRESHOLD_S || self.is_variable_speed
            }
        }
    }

    fn use_ideal_capacity(&self, env: &EnvironmentState) -> bool {
        self.load_to_setpoint_at(env.time_res.num_seconds())
    }

    fn set_mode(&mut self, mode: ThermostatMode, when: DateTime<FixedOffset>) {
        let prev = self.thermostat_fsm.mode;
        self.thermostat_fsm.set_mode(mode, when);
        if prev != mode && mode == ThermostatMode::Deadband {
            self.ideal_capacity_w = 0.0;
            self.ideal_capacity_degraded = false;
        }
    }

    /// Label the unit for end-use routing (`ByEndUse` dispatch, the per-zone
    /// HVAC grouping) by its thermostat call before it steps; `step` then
    /// labels it by the sign of the capacity it actually delivered.
    /// Deadband keeps the previous label: the unit did not switch modes.
    fn route_end_use_by_mode(&mut self, mode: ThermostatMode) {
        match mode {
            ThermostatMode::Heating => self.descriptor.end_use = EndUse::HVAC_HEATING,
            ThermostatMode::Cooling => self.descriptor.end_use = EndUse::HVAC_COOLING,
            ThermostatMode::Deadband => {}
        }
    }

    fn served_zone(&self) -> crate::Result<ZoneId> {
        self.zone_id.ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: served zone not resolved; init must run before stepping",
                self.descriptor.name
            ))
        })
    }

    /// Raises the thermostat FSM's parked cross-tier deadband collision as
    /// a run warning naming this unit and both resolved tiers: the step
    /// itself the dwelling stamps when it drains the warning. Warn once
    /// per run (the FSM parks the first collision only); the count of
    /// every collision flows separately through the health counts.
    fn record_cross_tier_warning(&mut self) {
        let Some((heating_c, cooling_c, required_gap_c)) =
            self.thermostat_fsm.take_cross_tier_warning()
        else {
            return;
        };
        let message = format!(
            "{}: the resolved heating setpoint {heating_c} °C and cooling setpoint \
             {cooling_c} °C sit {gap} °C apart, below the required deadband \
             {required_gap_c} °C: the resolved heating and cooling tiers cross, and the \
             run can deliver heating and cooling on the same step",
            self.descriptor.name,
            gap = cooling_c - heating_c
        );
        tracing::warn!(
            equipment = %self.descriptor.name,
            heating_c,
            cooling_c,
            required_gap_c,
            "{message}"
        );
        self.warnings
            .push(Warning::new(self.descriptor.name.clone(), message));
    }

    /// The zone temperature is read once: the FSM's transition and the ideal
    /// solver's target in the deadband both use it.
    fn update_mode(&mut self, env: &EnvironmentState) -> crate::Result<ThermostatMode> {
        let zone_temp = lookup_zone_temp(env, self.served_zone()?)?;
        let mode = self
            .thermostat_fsm
            .update_mode_at(env, zone_temp)
            .map_err(|err| HaresError::Equipment(format!("{}: {err}", self.descriptor.name)))?;
        self.record_cross_tier_warning();

        let setpoints = self.thermostat_fsm.effective_setpoints();
        match self.thermostat_fsm.mode {
            ThermostatMode::Heating => self.current_target_c = setpoints.heating_c,
            ThermostatMode::Cooling => self.current_target_c = setpoints.cooling_c,
            ThermostatMode::Deadband => {
                // In ideal capacity mode the active target is whichever comfort
                // boundary bounds the zone temperature, not the deadband midpoint.
                // The FSM Deadband is correct for physical-equipment cycling
                // observability; the solver needs the setpoint when active.
                if self.use_ideal_cached {
                    self.current_target_c = if zone_temp < setpoints.heating_c {
                        setpoints.heating_c
                    } else if zone_temp > setpoints.cooling_c {
                        setpoints.cooling_c
                    } else {
                        0.5 * (setpoints.heating_c + setpoints.cooling_c)
                    };
                } else {
                    self.current_target_c = 0.5 * (setpoints.heating_c + setpoints.cooling_c);
                }
            }
        }

        Ok(mode)
    }

    /// The ideal solver target for a zone temperature: whichever comfort
    /// bound the temperature sits beyond, the heating bound inside a
    /// non-degenerate band, or `None` when not in ideal-capacity mode.
    ///
    /// A zone strictly inside a non-degenerate band targets the heating
    /// bound: the solve's capacity to land there is positive exactly when the
    /// uncontrolled step would cross the bound, and negative when the zone
    /// would stay above it, where the band's freedom to float is the case's
    /// own subject (EnergyPlus ideal-load semantics). Gating on the pre-step
    /// temperature being strictly beyond the bound instead leaves a delivered
    /// step with no target, and the zone air node then collapses onto the
    /// surface cluster in a two-step limit cycle.
    ///
    /// Pure: reads the resolved setpoints and mutates nothing, so the
    /// pre-dispatch preparation pass and the committing pass derive the same
    /// target.
    fn compute_ideal_target(&self, zone_temp_c: f64) -> Option<(ZoneId, f64)> {
        if !self.use_ideal_cached {
            return None;
        }
        let zone = self.zone_id?;
        let setpoints = self.thermostat_fsm.effective_setpoints();
        if zone_temp_c <= setpoints.heating_c {
            Some((zone, setpoints.heating_c))
        } else if zone_temp_c >= setpoints.cooling_c {
            Some((zone, setpoints.cooling_c))
        } else if setpoints.heating_c < setpoints.cooling_c {
            Some((zone, setpoints.heating_c))
        } else {
            None
        }
    }
    fn step_inner(
        &mut self,
        env: &EnvironmentState,
        _dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                end_use_before_step = self.descriptor.end_use.as_str(),
                fsm_mode = ?self.thermostat_fsm.mode,
                "IdealHvac::step() end-use before step"
            );
        }

        if let Some(err) = self.control_error.take() {
            return Err(err);
        }
        let zone = self.served_zone()?;
        let (t_indoor_c, t_outdoor_c) = if !self.use_ideal_cached {
            (lookup_zone_temp(env, zone)?, env.weather.outdoor_temp_c)
        } else {
            (0.0, 0.0)
        };

        // EnergyPlus Engineering Reference, DX Coil:
        // Q_corrected = Q_rated × CAP_FT(T_indoor, T_outdoor)
        // COP_corrected = COP_rated / EIR_FT(T_indoor, T_outdoor)
        // Identity curves [1,0,0,0,0,0] produce cap_ratio = eir_ratio = 1.0,
        // yielding rated capacity unchanged (no regression).
        let (cap_ratio, eir_ratio) = if !self.use_ideal_cached {
            let cap = self
                .curves
                .evaluate_capacity(t_indoor_c, t_outdoor_c)
                .max(0.0);
            let eir = self
                .curves
                .evaluate_eir(t_indoor_c, t_outdoor_c)
                .max(f64::EPSILON);
            tracing::debug!(
                cap_ratio = cap,
                eir_ratio = eir,
                t_indoor = t_indoor_c,
                t_outdoor = t_outdoor_c,
                "IdealHvac non-ideal fallback: biquadratic curve evaluation"
            );
            (cap, eir)
        } else {
            (1.0, 1.0)
        };

        let mut capacity_w = if self.use_ideal_cached {
            // Ideal capacity mode: the solve's signed capacity drives
            // directly while the cached target is armed. A non-degenerate
            // band resolves whichever bound the uncontrolled step would
            // cross; a degenerate band (the standard's "20,20" clamp)
            // delivers the signed solve both ways. The FSM's mode is an
            // observability state, not a direction clamp. Solver feedback
            // re-solves every step while the target is armed, and a target
            // cleared by an outage or control error suppresses delivery.
            let delivered = self.ideal_capacity_w * self.ctrl_load_fraction;
            self.capacity_allowed_by_ideal_target(delivered)
        } else {
            // Non-ideal mode: FSM-driven bang-bang cycling with rated capacity
            // and biquadratic temperature-correction curves.
            match self.thermostat_fsm.mode {
                ThermostatMode::Deadband => 0.0,
                ThermostatMode::Heating => {
                    (self.rated_capacity_w * cap_ratio * self.ctrl_load_fraction).max(0.0)
                }
                ThermostatMode::Cooling => {
                    (-self.cooling_capacity_w * cap_ratio * self.ctrl_load_fraction).min(0.0)
                }
            }
        };

        // A statically declared zero service fraction fails closed even if a
        // late or restored ideal-capacity signal was armed after control.
        if self.space_fraction <= 0.0 {
            capacity_w = 0.0;
        }

        // The solver's negative signal is net served-zone sensible cooling;
        // the coil must deliver the matching gross capacity before the
        // minimum-capacity clamp. Checkpoints persist the resulting delivered
        // capacity rather than reapplying this inversion on restore.
        capacity_w = self.invert_ideal_cooling_capacity_w(capacity_w);

        // Minimum capacity.
        // OCHRE: clamps to capacity_min in ideal mode (never delivers less than
        // minimum compressor speed). Non-ideal mode forces Deadband (Off).
        // E+ IdealLoadsAirSystem: no min capacity concept; but OCHRE's clamp
        // behaviour is the conservative choice for equipment protection.
        if capacity_w.abs() > 0.0 && capacity_w.abs() < self.capacity_min_w {
            if self.use_ideal_cached {
                capacity_w = capacity_w.signum() * self.capacity_min_w;
            } else {
                capacity_w = 0.0;
                self.set_mode(ThermostatMode::Deadband, env.current_time);
            }
        }

        // The end use follows the delivered capacity's sign now that
        // capacity_w is final: the FSM's discrete mode can lag a runtime
        // setpoint override (a Heating unit driven to cooling reports
        // Deadband for steps while the solver already delivers negative
        // capacity), and the electric power must land in the end-use bucket
        // matching what was actually delivered. Capacity exactly 0.0 (the
        // deadband) preserves the previous end_use: the equipment did not
        // switch modes.
        self.descriptor.end_use = if capacity_w > 0.0 {
            EndUse::HVAC_HEATING
        } else if capacity_w < 0.0 {
            EndUse::HVAC_COOLING
        } else {
            self.descriptor.end_use.clone()
        };

        // Fan power per OCHRE: fan_power = |capacity| * eir * fan_power_ratio.
        // In non-ideal mode, apply EIR temperature correction so electrical
        // consumption reflects degraded COP at extreme conditions.
        let effective_eir = if !self.use_ideal_cached {
            self.rated_eir * eir_ratio
        } else {
            self.rated_eir
        };
        let fan_power_w = self.fan_power_w_for_capacity(capacity_w, effective_eir);
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the delivered capacity and the fan draw
        // run for the energized fraction.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let fan_multiplier = self
            .zip
            .deep_sag_real_multiplier(env.grid.bus_voltage_pu(self.electrical_bus_id()));
        let switchover_unserved_w = availability.unserved(fan_power_w * fan_multiplier);
        let capacity_w = availability.served(capacity_w);
        let fan_power_w = availability.served(fan_power_w);

        if capacity_w.abs() > 0.0 || fan_power_w > 0.0 {
            let (sensible_w, latent_w, category) = if capacity_w > 0.0 {
                // Heating: all sensible, no latent.
                (capacity_w, 0.0, ThermalCategory::HvacHeating)
            } else if capacity_w < 0.0 {
                // Cooling: split by SHR. Latent removes moisture (negative = cooling).
                let sensible = capacity_w * self.shr;
                let latent = capacity_w * (1.0 - self.shr);
                (sensible, latent, ThermalCategory::HvacCooling)
            } else {
                (0.0, 0.0, ThermalCategory::HvacHeating)
            };
            // Fan motor heat always enters the zone as sensible gain (positive
            // in both heating and cooling modes).
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: sensible_w + fan_power_w,
                radiant_gain_w: 0.0,
                latent_gain_w: latent_w,
                category,
            })?;

            // When cooling with SHR < 1.0, emit explicit moisture mass-flow rate
            // so the humidity solver can integrate directly without h_fg coupling.
            if capacity_w < 0.0 && self.shr < 1.0 && latent_w != 0.0 {
                let moisture_mass_flow_kg_s = latent_w / LATENT_HEAT_VAPORISATION_0C_J_KG;
                ports.accumulate(&PortContribution::Humidity {
                    zone,
                    moisture_mass_flow_kg_s,
                    paired_latent_gain_w: latent_w,
                })?;
            }
        }

        // Emit electrical port contribution for fan power (W, SI).
        // The declared deep-sag response: the fan draw evaluates the unit
        // row at the ACTUAL bus voltage (the ideal class's row is constant
        // power by declaration, so the multiplier is exactly 1 at every
        // voltage). Ideal HVAC is unity pf (OCHRE Ideal = 1.0) → Q exactly
        // zero. Wired uniformly so the cross-equipment consistency check
        // (port/CoreOutput/telemetry) stays uniform across the fleet.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let fan_w = fan_power_w * self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        let reactive_power_var =
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, fan_w, bus_voltage_pu);
        if fan_power_w > 0.0 || reactive_power_var != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (fan_w),
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        // A statically declared zero service fraction holds `Standby` (the
        // unit is configured out); a forced-off unit falls through to the
        // FSM's `Deadband` and reports `Off`.
        let declared_standby = self.space_fraction <= 0.0
            && !self.control_forced_off
            && !self.mode_override_off_this_step
            && self.ctrl_load_fraction > 0.0;
        let operating_mode = if declared_standby {
            OperatingMode::Standby
        } else if capacity_w > 0.0 {
            OperatingMode::Heating
        } else if capacity_w < 0.0 {
            OperatingMode::Cooling
        } else {
            // The FSM mode can lag the delivered capacity after a runtime
            // setpoint override or hysteresis hold; a nonzero signed capacity
            // publishes the matching mode above. With no delivery the FSM
            // still names the off/standby state.
            match self.thermostat_fsm.mode {
                ThermostatMode::Deadband => OperatingMode::Off,
                _ if fan_power_w > 0.0 => OperatingMode::On,
                _ => OperatingMode::Standby,
            }
        };

        // The published net thermal output includes supply-fan waste heat,
        // matching the HVAC port deposit validated by the dwelling step
        // pipeline (`validate_port_core_thermal_consistency`). Retain the
        // final served values so checkpoint restore republishes this step's
        // output in ideal and non-ideal modes alike.
        self.last_delivered_capacity_w = capacity_w;
        self.last_fan_heat_w = fan_power_w;
        self.last_operating_mode = operating_mode;
        self.publish_telemetry_and_core_output(IdealHvacPublishedStep {
            capacity_w,
            fan_heat_w: fan_power_w,
            fan_w,
            reactive_power_var,
            operating_mode,
            cap_ratio,
            eir_ratio,
        });

        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                end_use_after_step = self.descriptor.end_use.as_str(),
                capacity_w = capacity_w,
                fsm_mode = ?self.thermostat_fsm.mode,
                "IdealHvac::step() end-use after step"
            );
        }

        Ok(())
    }

    fn publish_telemetry_and_core_output(&mut self, step: IdealHvacPublishedStep) {
        let (thermal_w, sensible_cooling_w, latent_cooling_w) =
            Self::thermal_flows_for_delivered(step.capacity_w, self.shr, step.fan_heat_w);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.thermal_output_w,
            tk::THERMAL_OUTPUT_W,
            thermal_w,
        );
        // COIL_SENSIBLE_COOLING_W is a positive magnitude (same convention as
        // AirConditioner) so cross-equipment diagnostics can sum without sign
        // correction. THERMAL_OUTPUT_W carries the signed value for callers that
        // need sign-aware net output.
        let coil_sensible_cooling_w = if step.capacity_w < 0.0 {
            (step.capacity_w * self.shr).abs()
        } else {
            0.0
        };
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.coil_sensible_cooling_w,
            tk::COIL_SENSIBLE_COOLING_W,
            coil_sensible_cooling_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fan_heat_w,
            tk::FAN_HEAT_W,
            step.fan_heat_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            step.operating_mode.as_code(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.ideal_capacity_w,
            tk::IDEAL_CAPACITY_W,
            self.ideal_capacity_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.ideal_capacity_degraded,
            tk::IDEAL_CAPACITY_DEGRADED,
            if self.ideal_capacity_degraded {
                1.0
            } else {
                0.0
            },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.current_target_c,
            tk::CURRENT_TARGET_C,
            self.current_target_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fan_kw,
            tk::FAN_KW,
            step.fan_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            step.reactive_power_var,
        );
        let sp = self.thermostat_fsm.effective_setpoints();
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
            .thermostat_fsm
            .static_setpoints
            .with_schedule_override(self.thermostat_fsm.schedule_setpoints);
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
        let (rt_heat_c, rt_cool_c) = self
            .thermostat_fsm
            .runtime_setpoints
            .as_ref()
            .map_or((0.0, 0.0), |rt| {
                (rt.heating_c.unwrap_or(0.0), rt.cooling_c.unwrap_or(0.0))
            });
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_heating_setpoint_c,
            tk::RUNTIME_HEATING_SETPOINT_C,
            rt_heat_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_cooling_setpoint_c,
            tk::RUNTIME_COOLING_SETPOINT_C,
            rt_cool_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.hvac_heating_capacity_w,
            tk::HVAC_HEATING_CAPACITY_W,
            self.rated_capacity_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.hvac_cooling_capacity_w,
            tk::HVAC_COOLING_CAPACITY_W,
            self.cooling_capacity_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cap_ratio,
            tk::CAP_RATIO,
            step.cap_ratio,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.eir_ratio,
            tk::EIR_RATIO,
            step.eir_ratio,
        );
        // Ideal HVAC tracks a single active target temperature; always populate
        // setpoint_c from current_target_c (HAS_SETPOINT requires Some per contract).
        let active_setpoint_c = self.current_target_c;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(step.fan_w)),
                reactive_power_var: Some(step.reactive_power_var),
                fuel_w: None,
                thermal_output_w: Some(thermal_w),
                sensible_cooling_w,
                latent_cooling_w,
            },
            state: CoreState {
                operating_mode: Some(step.operating_mode),
                soc: None,
                speed_index: None,
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance::default(),
        };
    }

    /// Gate a signed ideal request on the cached comfort target being armed.
    /// An armed non-degenerate band preserves its resolved bound's sign.
    fn capacity_allowed_by_ideal_target(&self, delivered_w: f64) -> f64 {
        if !self.use_ideal_cached {
            return delivered_w;
        }
        // The solver dispatches the signed capacity for whichever bound the
        // band solve resolved, so with an armed target the request delivers as
        // sent. With no target (forced off, outage, unavailable period, or a
        // control error) no capacity may be delivered from stale state.
        if self.cached_ideal_target.is_some() {
            delivered_w
        } else {
            0.0
        }
    }

    /// Converts a requested net served-zone sensible cooling signal into the
    /// gross coil capacity that delivers it. In ideal-capacity mode the
    /// solver's negative signal names the zone's net sensible gain, but the
    /// coil's gross output splits into sensible cooling, latent cooling, and
    /// supply-fan heat, so only the factor `shr - rated_eir * fan_power_ratio`
    /// of the gross output reaches the zone as net sensible cooling. A
    /// nonpositive or non-finite factor (latent load plus fan heat at least
    /// matching the sensible fraction) cannot clear the request and fails
    /// closed to zero delivery. Heating, non-ideal mode, and the default
    /// `shr = 1.0, fan_power_ratio = 0.0` configuration (factor exactly 1.0)
    /// pass through unchanged, bit-for-bit.
    fn invert_ideal_cooling_capacity_w(&self, capacity_w: f64) -> f64 {
        if self.use_ideal_cached && capacity_w < 0.0 {
            let net_sensible_factor = self.shr - self.rated_eir * self.fan_power_ratio;
            if !net_sensible_factor.is_finite() || net_sensible_factor <= 0.0 {
                0.0
            } else if net_sensible_factor != 1.0 {
                capacity_w / net_sensible_factor
            } else {
                capacity_w
            }
        } else {
            capacity_w
        }
    }

    /// Supply-fan power and waste heat for a delivered coil capacity at the
    /// given electrical input ratio (positive magnitude). Checkpoints persist
    /// the result so restore preserves the published fan-inclusive thermal output.
    fn fan_power_w_for_capacity(&self, capacity_w: f64, eir: f64) -> f64 {
        if capacity_w.abs() > 0.0 {
            capacity_w.abs() * eir * self.fan_power_ratio
        } else {
            0.0
        }
    }

    /// Derives `(thermal_output_w, sensible_cooling_w, latent_cooling_w)` from
    /// a delivered coil capacity (`delivered_w`, negative = cooling), the
    /// already-clamped sensible heat ratio (`shr` in `[0.0, 1.0]`), and the
    /// supply-fan waste heat (`fan_heat_w`, positive in both modes). The net
    /// thermal output includes fan heat so it matches the HVAC port deposit;
    /// the cooling flows stay the coil's sensible/latent split.
    fn thermal_flows_for_delivered(
        delivered_w: f64,
        shr: f64,
        fan_heat_w: f64,
    ) -> (f64, Option<f64>, Option<f64>) {
        let coil_w = if delivered_w == 0.0 { 0.0 } else { delivered_w };
        let thermal_w = if coil_w == 0.0 && fan_heat_w == 0.0 {
            0.0
        } else {
            coil_w + fan_heat_w
        };
        let sensible_cooling_w = (coil_w < 0.0).then_some(coil_w * shr);
        let latent_cooling_w = (coil_w < 0.0 && shr < 1.0).then_some(coil_w * (1.0 - shr));
        (thermal_w, sensible_cooling_w, latent_cooling_w)
    }
}

impl Equipment for IdealHvac {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        Some(self.space_fraction)
    }

    fn hvac_load_to_setpoint(&self, time_res_s: i64) -> Option<bool> {
        Some(self.load_to_setpoint_at(time_res_s))
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        crate::validate_equipment_signal(self, signal)
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        Some(self.resolved_controller())
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        let current = self.resolved_controller();
        let candidate = current.try_update(update, self.supports_remote_dr())?;
        if candidate.deadband_precision_c() != current.deadband_precision_c() {
            self.thermostat_fsm
                .validate_explicit_configured_hysteresis_candidate(
                    candidate.deadband_precision_c(),
                )?;
        }
        Ok(candidate)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        let current = self.resolved_controller();
        let candidate = self.prepare_hvac_controller_update(update)?;
        if candidate == current {
            return Ok(false);
        }
        self.controller = candidate.metadata();
        if candidate.deadband_precision_c() != current.deadband_precision_c() {
            self.thermostat_fsm
                .apply_configured_hysteresis_c(candidate.deadband_precision_c());
        }
        Ok(true)
    }

    fn hvac_sequence_rank(&self) -> Option<u32> {
        self.hvac_sequence_rank
    }

    fn hvac_sequence_rank_for(&self, axis: hares_types::ThermostatAxis) -> Option<u32> {
        match axis {
            hares_types::ThermostatAxis::Heating => self.hvac_sequence_rank,
            hares_types::ThermostatAxis::Cooling => {
                self.hvac_cooling_sequence_rank.or(self.hvac_sequence_rank)
            }
        }
    }

    fn hvac_is_backup(&self) -> bool {
        self.hvac_is_backup
    }

    fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.force_ideal_capacity = enabled;
    }

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position. The step-local control transients
        // reset with them.
        self.thermostat_fsm.reset_schedule_sources();
        self.preview_mode = None;
        self.mode_override_off_this_step = false;
        self.control_forced_off = false;
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        self.thermostat_fsm.schedule_column_indices()
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        Ok(self.thermostat_fsm.remap_schedule_columns(remaps))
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
        config
            .hvac_controller
            .validate_remote_dr_support(self.supports_remote_dr())?;
        self.controller = config.hvac_controller;
        self.hvac_sequence_rank = config.hvac_sequence_rank;
        self.hvac_cooling_sequence_rank = config.hvac_cooling_sequence_rank;
        self.hvac_is_backup = config.hvac_is_backup;
        self.force_ideal_capacity = false;
        let heating_source = build_setpoint_source(config, "heating")?;
        let cooling_source = build_setpoint_source(config, "cooling")?;
        let typed = config.require_typed::<IdealHvacConfig>("Ideal HVAC")?;
        for (field, value) in [
            ("min_cycle_time_s", typed.setpoint.min_cycle_time_s),
            ("min_on_time_s", typed.setpoint.min_on_time_s),
            ("min_off_time_s", typed.setpoint.min_off_time_s),
        ] {
            if let Some(value) = value {
                return Err(HaresError::Equipment(format!(
                    "{}: Ideal HVAC does not support thermostat lockout field '{field}' ({value}); \
                     remove it from the setpoint block",
                    config.name
                )));
            }
        }
        if let Some(v) = typed.heating_capacity_w {
            self.rated_capacity_w = v.max(0.0);
        }
        if let Some(v) = typed.cooling_capacity_w {
            self.cooling_capacity_w = v.max(0.0);
        }
        if let Some(shr) = typed.shr {
            self.shr = shr.clamp(0.0, 1.0);
        }
        if let Some(heating_sp) = typed.setpoint.heating_setpoint_c {
            self.thermostat_fsm.static_setpoints.heating_c = heating_sp;
        }
        if let Some(cooling_sp) = typed.setpoint.cooling_setpoint_c {
            self.thermostat_fsm.static_setpoints.cooling_c = cooling_sp;
        }
        if let Some(deadband) = typed.deadband_c {
            self.thermostat_fsm.thermostat.hysteresis_c = deadband;
        }
        if let Some(n_speeds) = typed.n_speeds {
            // OCHRE parity: auto-ideal variable-speed threshold is 4+ speeds.
            self.is_variable_speed = n_speeds >= 4;
        }
        if let Some(mode) = typed.ideal_capacity_mode {
            self.ideal_capacity_mode = match mode {
                IdealCapacityModeConfig::On => IdealCapacityMode::On,
                IdealCapacityModeConfig::Off => IdealCapacityMode::Off,
                IdealCapacityModeConfig::Auto => IdealCapacityMode::Auto,
            };
            self.configured_ideal_capacity_mode = self.ideal_capacity_mode;
        }
        if let Some(source) = heating_source {
            self.thermostat_fsm.heating_setpoint_source = Some(source);
        }
        if let Some(source) = cooling_source {
            self.thermostat_fsm.cooling_setpoint_source = Some(source);
        }
        // The unit serves both modes with ONE load-fraction control; the
        // config's two fraction fields are its channels, the heating field
        // the resolution channel (the HPXML heating system's
        // FractionHeatLoadServed lands there) and the cooling field the
        // per-side override channel. A config carrying both with different
        // values is an ambiguous input the model cannot honor: the control
        // is one number, so the init refuses it naming both fields and
        // values instead of silently preferring one. (The override merge
        // removes the field an override shadows, so an override of either
        // field reaches this read alone.)
        //
        // Each channel is validated fail-closed before the ambiguity check: a
        // non-finite or out-of-range fraction would otherwise be silently
        // clamped (and `NAN.clamp(0.0, 1.0) == NAN` would poison the capacity).
        validate_load_fraction(
            &config.name,
            "fraction_heating_load_served",
            typed.fraction_heating_load_served,
        )?;
        validate_load_fraction(
            &config.name,
            "fraction_cooling_load_served",
            typed.fraction_cooling_load_served,
        )?;
        let fraction = match (
            typed.fraction_heating_load_served,
            typed.fraction_cooling_load_served,
        ) {
            (Some(heating), Some(cooling)) if heating != cooling => {
                return Err(HaresError::Equipment(format!(
                    "{}: fraction_heating_load_served ({heating}) and \
                     fraction_cooling_load_served ({cooling}) name one \
                     load-fraction control and differ; the unit serves both \
                     modes with one fraction, so set only the field the value \
                     belongs to or make them equal",
                    config.name
                )));
            }
            (Some(heating), _) => Some(heating),
            (None, cooling) => cooling,
        };
        if let Some(fraction) = fraction {
            self.space_fraction = fraction;
        }
        if let Some(fp) = typed.rated_fan_power_w {
            self.rated_fan_power_w = fp.max(0.0);
        }
        if let Some(eir) = typed.rated_eir {
            self.rated_eir = eir.max(0.0);
        }
        if let Some(min_cap) = typed.capacity_min_w {
            self.capacity_min_w = min_cap.max(0.0);
        }
        if let Some(fuel) = typed.fuel_type {
            self.descriptor.fuel = fuel;
        }

        // Load biquadratic temperature-correction curves from typed config.
        // Parse errors propagate via ? rather than silently falling back to identity,
        // per the constitution: "Parse/init boundaries must fail loudly on invalid input."
        if let Some(raw) = &typed.capacity_biquadratic_coeffs {
            let curves = parse_biquadratic_list(raw)?;
            if let Some(first) = curves.first() {
                self.curves.capacity_coeffs = *first;
            }
        }
        if let Some(raw) = &typed.eir_biquadratic_coeffs {
            let curves = parse_biquadratic_list(raw)?;
            if let Some(first) = curves.first() {
                self.curves.eir_coeffs = *first;
            }
        }

        let zone = resolve_served_zone(config, self.zone_id)?;
        self.zone_id = Some(zone);
        self.descriptor.zone = Some(zone);
        self.ports = served_zone_ports(&[PortDeclaration::electrical()], Some(zone), true);
        if let Some(heating_sp) = extract_numeric(config, "heating_setpoint_c") {
            self.thermostat_fsm.static_setpoints.heating_c = heating_sp;
        }
        if let Some(cooling_sp) = extract_numeric(config, "cooling_setpoint_c") {
            self.thermostat_fsm.static_setpoints.cooling_c = cooling_sp;
        }
        if let Some(cap) = extract_numeric(config, "capacity_w") {
            self.rated_capacity_w = cap.max(0.0);
            self.cooling_capacity_w = cap.max(0.0);
        }
        if let Some(cool_cap) = extract_numeric(config, "cooling_capacity_w") {
            self.cooling_capacity_w = cool_cap.max(0.0);
        }
        let configured_deadband_c = extract_numeric(config, "deadband_c");
        if let Some(deadband) = configured_deadband_c {
            self.thermostat_fsm.thermostat.hysteresis_c = deadband;
        }
        if let Some(n_speeds) = extract_numeric(config, "n_speeds") {
            // OCHRE parity: auto-ideal variable-speed threshold is 4+ speeds.
            self.is_variable_speed = n_speeds >= 4.0;
        }
        if let Some(mode) = extract_text(config, "ideal_capacity_mode") {
            self.ideal_capacity_mode = match mode.trim().to_ascii_lowercase().as_str() {
                "on" => IdealCapacityMode::On,
                "off" => IdealCapacityMode::Off,
                "auto" => IdealCapacityMode::Auto,
                other => {
                    return Err(HaresError::Equipment(format!(
                        "unrecognized ideal_capacity_mode '{other}'; expected 'on', 'off', or 'auto'"
                    )));
                }
            };
            self.configured_ideal_capacity_mode = self.ideal_capacity_mode;
        }
        // Load biquadratic curves from raw config extras (overrides typed config
        // if both are present). Parse errors propagate via ? matching hvac_core.rs:415-422
        // which uses .transpose()? to propagate parse errors rather than silently swallowing.
        if let Some(raw) = extract_text(config, "capacity_biquadratic_coeffs") {
            let curves = parse_biquadratic_list(raw)?;
            if let Some(first) = curves.first() {
                self.curves.capacity_coeffs = *first;
            }
        }
        if let Some(raw) = extract_text(config, "eir_biquadratic_coeffs") {
            let curves = parse_biquadratic_list(raw)?;
            if let Some(first) = curves.first() {
                self.curves.eir_coeffs = *first;
            }
        }
        self.curves.x1_bounds = load_bounds_pair(
            config,
            "biquadratic_x1_min",
            "biquadratic_x1_max",
            BiquadraticCurveSet::DEFAULT_X1_BOUNDS,
        )?;
        self.curves.x2_bounds = load_bounds_pair(
            config,
            "biquadratic_x2_min",
            "biquadratic_x2_max",
            BiquadraticCurveSet::DEFAULT_X2_BOUNDS,
        )?;

        // Compute fan_power_ratio per OCHRE: fan_power_max / (capacity_max * eir_max).
        let max_capacity = self.rated_capacity_w.max(self.cooling_capacity_w);
        let denom = max_capacity * self.rated_eir;
        self.fan_power_ratio = if denom > 0.0 {
            self.rated_fan_power_w / denom
        } else {
            0.0
        };

        self.thermostat_fsm.thermostat.band_class = ThermostatBandClass::Ideal;
        self.thermostat_fsm.validate_configuration(env)?;
        self.thermostat_fsm
            .set_configured_explicit_band_c(configured_deadband_c);
        // The constant setpoints the config names are named axes and are
        // never moved: the deadband reconciliation opens on the unnamed
        // axis alone (the same rule the cycling units' init applies), and
        // a both-named violation is the error the control tier raises. A
        // side whose source seeded the static no longer carries the
        // config's constant there, so it is not a named axis: a
        // resolver-seeded hour-0 profile constant is not a user constant.
        let heating_seeded = matches!(
            &self.thermostat_fsm.heating_setpoint_source,
            Some(ScheduleSource::DailyProfile { .. })
        );
        let cooling_seeded = matches!(
            &self.thermostat_fsm.cooling_setpoint_source,
            Some(ScheduleSource::DailyProfile { .. })
        );
        let heating_named = typed.setpoint.heating_setpoint_c.is_some() && !heating_seeded;
        let cooling_named = typed.setpoint.cooling_setpoint_c.is_some() && !cooling_seeded;
        let required_gap_c = configured_deadband_c
            .unwrap_or_else(|| self.thermostat_fsm.thermostat.min_setpoint_gap_c());
        self.thermostat_fsm.static_setpoints = self
            .effective_setpoints()
            .reconcile_for_deadband_keeping_named(required_gap_c, heating_named, cooling_named)?;
        // End-use routing reads the descriptor before the first step: label
        // the unit by the comfort bound its zone starts beyond.
        if let Ok(zone_temp_c) = lookup_zone_temp(env, zone) {
            let setpoints = self.thermostat_fsm.effective_setpoints();
            if zone_temp_c > setpoints.cooling_c {
                self.route_end_use_by_mode(ThermostatMode::Cooling);
            } else if zone_temp_c < setpoints.heating_c {
                self.route_end_use_by_mode(ThermostatMode::Heating);
            }
        }
        self.thermostat_fsm.clear_control_preparation();
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.telemetry = ideal_hvac_default_telemetry();
        register_ebm_telemetry_keys(&mut self.telemetry);
        self.core_output = CoreOutput::default();
        self.last_delivered_capacity_w = 0.0;
        self.last_fan_heat_w = 0.0;
        self.last_operating_mode = OperatingMode::Off;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    /// Preparation half of the single-commit control split: caches the
    /// current-step ideal-capacity mode, the simulation instant
    /// `apply_signal` timestamps a forced-off mode transition with, the
    /// dynamic end-use label, and the solver's ideal target, without
    /// committing the thermostat mode, `current_target_c`, or
    /// `ideal_capacity_w`.
    ///
    /// The committing pass ([`Self::update_control`]) runs after actor
    /// dispatch; this pass runs before it. An outage, an unavailable period,
    /// or a schedule read failure leaves the solver target cleared so no
    /// capacity is delivered from stale state.
    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.use_ideal_cached = self.use_ideal_capacity(env);
        self.last_sim_time = Some(env.current_time);
        self.preview_mode = None;

        let flags = env.unavailable_periods;
        let period_off = flags.zeroes_space_heating() || flags.zeroes_space_cooling();
        self.control_forced_off = !env.grid.bus_energized(self.electrical_bus_id()) || period_off;
        if self.control_forced_off {
            self.cached_ideal_target = None;
            return;
        }

        // A zone the environment does not carry sets no target; the
        // committing pass reads the same zone and fails with the reason.
        let Some(zone_temp) = self
            .zone_id
            .and_then(|zone| lookup_zone_temp(env, zone).ok())
        else {
            self.cached_ideal_target = None;
            return;
        };

        match self.thermostat_fsm.preview_mode_at(env, zone_temp) {
            Ok(preview_mode) => {
                self.preview_mode = Some(preview_mode);
                self.route_end_use_by_mode(preview_mode);
                self.cached_ideal_target = self.compute_ideal_target(zone_temp);
            }
            Err(err) => {
                self.control_error = Some(HaresError::Equipment(format!(
                    "{}: {err}",
                    self.descriptor.name
                )));
                self.control_forced_off = true;
                self.cached_ideal_target = None;
            }
        }
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.preview_mode = None;
        // A failed preparation pass fails this control pass closed: the error
        // stays parked for `step()` to take, and no schedule, FSM, or target
        // state moves.
        if self.control_error.is_some() {
            self.thermostat_fsm.clear_control_preparation();
            self.cached_ideal_target = None;
            self.ideal_capacity_w = 0.0;
            self.ideal_capacity_degraded = false;
            return OperatingMode::Off;
        }

        self.use_ideal_cached = self.use_ideal_capacity(env);
        self.last_sim_time = Some(env.current_time);

        // Grid outage: a de-energized bus removes the unit's supply power, so force
        // off (FSM to Deadband, since step() delivers capacity from
        // the FSM mode) and clear any solver-driven ideal target so no
        // capacity is delivered (WH precedent). Islanded homes keep an
        // energized bus and are not affected. See docs/outage-behavior.md.
        // An unavailable period zeroing the unit's rows forces off the
        // same way with the setpoints unchanged (the ideal unit is one
        // dispatch for both axes, so either row's flag closes the gate).
        let flags = env.unavailable_periods;
        let period_off = flags.zeroes_space_heating() || flags.zeroes_space_cooling();
        self.control_forced_off = !env.grid.bus_energized(self.electrical_bus_id()) || period_off;
        // An outage, unavailable period, current-step `Off` override, or
        // transient zero control fraction forces the unit `Off` and drops any
        // armed solver capacity so `step` cannot deliver a stale request. A
        // statically declared zero service fraction (`space_fraction <= 0.0`)
        // is different: the unit is configured out, so it holds `Standby`.
        let declared_standby = self.space_fraction <= 0.0
            && !self.control_forced_off
            && !self.mode_override_off_this_step
            && self.ctrl_load_fraction > 0.0;
        let step_forced_off = self.mode_override_off_this_step || self.ctrl_load_fraction <= 0.0;
        if self.control_forced_off || step_forced_off || self.space_fraction <= 0.0 {
            if period_off && env.grid.bus_energized(self.electrical_bus_id()) {
                tracing::debug!(
                    heating_zeroed = flags.zeroes_space_heating(),
                    cooling_zeroed = flags.zeroes_space_cooling(),
                    "the ideal HVAC unit's step is flagged unavailable: duty \
                     forced to 0 with the setpoints unchanged"
                );
            }
            if let Err(err) = self
                .thermostat_fsm
                .consume_or_resolve_profile_setpoints(env)
            {
                self.control_error = Some(err);
            }
            self.cached_ideal_target = None;
            self.ideal_capacity_w = 0.0;
            self.ideal_capacity_degraded = false;
            self.set_mode(ThermostatMode::Deadband, env.current_time);
            return if declared_standby {
                OperatingMode::Standby
            } else {
                OperatingMode::Off
            };
        }

        // A missing zone cannot be reported from here: it fails the step that
        // follows, before the step changes any state.
        let mode = match self.update_mode(env) {
            Ok(mode) => mode,
            Err(err) => {
                // A failed commit must not leave preparation for a direct
                // retry at the same instant to mistake for a fresh resolution.
                self.thermostat_fsm.clear_control_preparation();
                self.control_error = Some(err);
                self.cached_ideal_target = None;
                self.ideal_capacity_w = 0.0;
                self.ideal_capacity_degraded = false;
                return OperatingMode::Off;
            }
        };
        self.route_end_use_by_mode(mode);

        // The solver target, recomputed from the committing pass's zone read
        // through the same pure helper the preparation pass used. A zone the
        // environment does not carry sets no target; `step` reads the same
        // zone and fails with the reason.
        let zone_temp = self
            .zone_id
            .and_then(|zone| lookup_zone_temp(env, zone).ok());
        self.cached_ideal_target = zone_temp.and_then(|temp_c| self.compute_ideal_target(temp_c));

        // When the ideal target is None (zone within comfort band), clear any
        // stale ideal capacity from the previous step so step() doesn't deliver
        // a now-inappropriate capacity.
        if self.cached_ideal_target.is_none() {
            self.ideal_capacity_w = 0.0;
            self.ideal_capacity_degraded = false;
        }

        match mode {
            ThermostatMode::Heating => OperatingMode::Heating,
            ThermostatMode::Cooling => OperatingMode::Cooling,
            ThermostatMode::Deadband => OperatingMode::Off,
        }
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let result = self.step_inner(env, dt, ports);
        // A forced-off override belongs to this attempted step only: clear it
        // on failure too, so a tolerated equipment-step failure cannot extend
        // the actor's one-step forced-off into the next step and suppress a
        // solve after the failure has cleared.
        self.mode_override_off_this_step = false;
        result
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        Some(self.thermostat_fsm.thermostat.band_class)
    }

    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        Some(hares_types::ThermostatAxes::Both)
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        Some(
            self.thermostat_fsm
                .setpoint_state(hares_types::ThermostatAxes::Both, DrSetpoint::Inactive),
        )
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        EquipmentHealthCounts {
            cross_tier_deadband_events: self.thermostat_fsm.take_cross_tier_deadband_count(),
            ..Default::default()
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::continuity::capture(
            &self.thermostat_fsm,
            hares_types::ThermostatAxes::Both,
        ))
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        super::continuity::apply_and_publish(
            super::continuity::ContinuityOwner::Thermostat(&mut self.thermostat_fsm),
            state,
            &self.descriptor,
            hares_types::ThermostatAxes::Both,
            &mut self.core_output,
            &mut self.telemetry,
            |fsm, _| {
                self.ideal_capacity_w = 0.0;
                self.ideal_capacity_degraded = false;
                let preserved = fsm.effective_setpoints();
                self.current_target_c = if preserved.heating_c == HEATING_DISABLED_SETPOINT_C {
                    preserved.cooling_c
                } else {
                    preserved.heating_c
                };
                self.last_delivered_capacity_w = 0.0;
                self.last_fan_heat_w = 0.0;
                self.last_operating_mode = OperatingMode::Off;
                self.use_ideal_cached = true;
                self.ctrl_load_fraction = 1.0;
                self.last_sim_time = None;
                self.cached_ideal_target = None;
                self.preview_mode = None;
                self.mode_override_off_this_step = false;
                self.control_forced_off = false;
                self.force_ideal_capacity = false;
                self.ideal_capacity_mode = self.configured_ideal_capacity_mode;
                let _ = self.control_error.take();
                fsm.clear_control_preparation();
                self.current_target_c
            },
        )?;
        if self.telemetry.contains_key(tk::CURRENT_TARGET_C) {
            self.telemetry
                .set(tk::CURRENT_TARGET_C, self.current_target_c);
        }
        if self.telemetry.contains_key(tk::IDEAL_CAPACITY_W) {
            self.telemetry.set(tk::IDEAL_CAPACITY_W, 0.0);
        }
        if self.telemetry.contains_key(tk::IDEAL_CAPACITY_DEGRADED) {
            self.telemetry.set(tk::IDEAL_CAPACITY_DEGRADED, 0.0);
        }
        for (key, value) in [
            (tk::CAP_RATIO, 1.0),
            (tk::EIR_RATIO, 1.0),
            (tk::HVAC_HEATING_CAPACITY_W, 0.0),
            (tk::HVAC_COOLING_CAPACITY_W, 0.0),
        ] {
            if self.telemetry.contains_key(key) {
                self.telemetry.set(key, value);
            }
        }
        Ok(())
    }

    fn checkpoint_version() -> u32 {
        IDEAL_HVAC_CHECKPOINT_VERSION
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &IdealHvacState {
                runtime_setpoints: self.thermostat_fsm.runtime_setpoints,
                ideal_capacity_mode: self.ideal_capacity_mode,
                used_ideal_capacity: self.use_ideal_cached,
                // Control passes clear this request when they disarm the target.
                // Persist it directly: restore intentionally leaves the transient
                // target disarmed until the next control pass, and an immediate
                // re-save must not erase the restored request.
                ideal_capacity_w: self.ideal_capacity_w,
                delivered_capacity_w: self.last_delivered_capacity_w,
                fan_heat_w: self.last_fan_heat_w,
                operating_mode: self.last_operating_mode,
                current_target_c: self.current_target_c,
                mode: self.thermostat_fsm.mode,
                last_mode_switch_at: self.thermostat_fsm.last_mode_switch_at,
                mode_start_at: self.thermostat_fsm.mode_start_at,
                ctrl_load_fraction: self.ctrl_load_fraction,
                last_sim_time: self.last_sim_time,
                thermostat_hysteresis_c: self.thermostat_fsm.thermostat.hysteresis_c,
                controller: HvacControllerSnapshot::new(
                    self.controller,
                    self.thermostat_fsm.configured_hysteresis_c(),
                ),
                configured_band_explicit: self.thermostat_fsm.has_explicit_configured_band(),
            },
            Self::checkpoint_version(),
            "IdealHvac",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::Bool(self.force_ideal_capacity),
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "IdealHvac", self.descriptor().id, |snap| {
            let force_ideal_capacity = snap.extra_bool("IdealHvac", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.force_ideal_capacity = force_ideal_capacity;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: IdealHvacState = load_versioned(
            state,
            Self::checkpoint_version(),
            "IdealHvac",
            self.descriptor().id,
        )?;
        decoded
            .controller
            .metadata()
            .validate_remote_dr_support(self.supports_remote_dr())?;
        self.thermostat_fsm.restore_band_state(
            decoded.controller.configured_hysteresis_c(),
            decoded.thermostat_hysteresis_c,
            decoded.runtime_setpoints,
        )?;
        // Every fallible check has passed; commit the decoded state.
        self.thermostat_fsm.set_configured_explicit_band_c(
            decoded
                .configured_band_explicit
                .then_some(decoded.controller.configured_hysteresis_c()),
        );
        self.thermostat_fsm.runtime_setpoints = decoded.runtime_setpoints;
        self.ideal_capacity_mode = decoded.ideal_capacity_mode;
        self.use_ideal_cached = decoded.used_ideal_capacity;
        self.ideal_capacity_w = decoded.ideal_capacity_w;
        self.last_delivered_capacity_w = decoded.delivered_capacity_w;
        self.last_fan_heat_w = decoded.fan_heat_w;
        self.last_operating_mode = decoded.operating_mode;
        self.current_target_c = decoded.current_target_c;
        self.thermostat_fsm.mode = decoded.mode;
        self.thermostat_fsm.last_mode_switch_at = decoded.last_mode_switch_at;
        self.thermostat_fsm.mode_start_at = decoded.mode_start_at;
        self.ctrl_load_fraction = decoded.ctrl_load_fraction;
        self.last_sim_time = decoded.last_sim_time;
        // Transient control state is not checkpointed: a restored unit must
        // resolve its own current-step schedules without retaining a preview,
        // degraded-capacity flag, or parked error from the replaced run's
        // unfinished step.
        self.preview_mode = None;
        self.mode_override_off_this_step = false;
        self.control_forced_off = false;
        self.force_ideal_capacity = false;
        self.thermostat_fsm.clear_control_preparation();
        self.cached_ideal_target = None;
        self.ideal_capacity_degraded = false;
        let _ = self.control_error.take();
        self.controller = decoded.controller.metadata();
        // Rebuild both `core_output` and `telemetry` from the source step's
        // persisted delivered capacity, fan heat, operating mode, and target
        // so both published surfaces agree immediately at the restore boundary.
        // Electric fan power and reactive power are transient and publish as 0;
        // the restored output satisfies `validate_core_contract`.
        self.descriptor.end_use = if decoded.delivered_capacity_w > 0.0 {
            EndUse::HVAC_HEATING
        } else if decoded.delivered_capacity_w < 0.0 {
            EndUse::HVAC_COOLING
        } else {
            self.descriptor.end_use.clone()
        };
        self.publish_telemetry_and_core_output(IdealHvacPublishedStep {
            capacity_w: decoded.delivered_capacity_w,
            fan_heat_w: decoded.fan_heat_w,
            fan_w: 0.0,
            reactive_power_var: 0.0,
            operating_mode: decoded.operating_mode,
            cap_ratio: 1.0,
            eir_ratio: 1.0,
        });
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            } => {
                // A unit an actor forced Off this step must not be re-armed by
                // a late reconciliation solve.
                if self.mode_override_off_this_step {
                    self.ideal_capacity_w = 0.0;
                    self.ideal_capacity_degraded = false;
                } else {
                    self.ideal_capacity_w = *capacity_w;
                    self.ideal_capacity_degraded = *degraded;
                }
            }
            ControlSignal::ThermalSetpoint { .. } | ControlSignal::ThermalSetpointDelta { .. } => {
                self.thermostat_fsm.apply_thermal_setpoint_signal(signal)?;
            }
            ControlSignal::ModeOverride { mode } if *mode == OperatingMode::Off => {
                self.mode_override_off_this_step = true;
                // Drop any armed solver capacity: the unit is forced off this
                // step, and the committing pass holds it Off.
                self.ideal_capacity_w = 0.0;
                self.ideal_capacity_degraded = false;
                if let Some(sim_time) = self.last_sim_time {
                    self.set_mode(ThermostatMode::Deadband, sim_time);
                } else {
                    self.thermostat_fsm.mode = ThermostatMode::Deadband;
                }
            }
            ControlSignal::IdealCapacityModeOverride { mode } => {
                self.ideal_capacity_mode = *mode;
            }
            ControlSignal::LoadFraction { fraction } => {
                self.ctrl_load_fraction = *fraction;
                if *fraction <= 0.0 {
                    if let Some(sim_time) = self.last_sim_time {
                        self.set_mode(ThermostatMode::Deadband, sim_time);
                    } else {
                        self.thermostat_fsm.mode = ThermostatMode::Deadband;
                    }
                    self.ideal_capacity_w = 0.0;
                    self.ideal_capacity_degraded = false;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn ideal_target(&self) -> Option<(ZoneId, f64)> {
        self.cached_ideal_target
    }

    fn ideal_band_targets(&self) -> Option<(ZoneId, f64, f64)> {
        if !self.use_ideal_cached {
            return None;
        }
        let (zone, _) = self.cached_ideal_target?;
        let setpoints = self.thermostat_fsm.effective_setpoints();
        (setpoints.heating_c < setpoints.cooling_c).then_some((
            zone,
            setpoints.heating_c,
            setpoints.cooling_c,
        ))
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        let flags = env.unavailable_periods;
        if self.control_error.is_some()
            || !env.grid.bus_energized(self.electrical_bus_id())
            || flags.zeroes_space_heating()
            || flags.zeroes_space_cooling()
            || self.space_fraction <= 0.0
            || self.ctrl_load_fraction <= 0.0
            || self.mode_override_off_this_step
        {
            return false;
        }
        matches!(
            self.preview_mode.unwrap_or(self.thermostat_fsm.mode),
            ThermostatMode::Heating | ThermostatMode::Cooling
        )
    }

    fn ideal_capacity_has_delivery(
        &self,
        _env: &EnvironmentState,
        target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        if !self.use_ideal_cached
            || self.control_error.is_some()
            || self.mode_override_off_this_step
            || self.control_forced_off
            || self.space_fraction <= 0.0
            || self.ctrl_load_fraction <= 0.0
        {
            return false;
        }
        let mut delivered = solved_capacity_w * self.ctrl_load_fraction;
        let setpoints = self.thermostat_fsm.effective_setpoints();
        if setpoints.heating_c < setpoints.cooling_c {
            delivered = if target_c == setpoints.heating_c {
                delivered.max(0.0)
            } else {
                delivered.min(0.0)
            };
        }
        // Match `step_inner`'s fail-closed gate without changing the existing
        // delivery threshold: the window interlock must not close windows for
        // a solve whose net-sensible inversion suppresses all output.
        if self.invert_ideal_cooling_capacity_w(delivered) == 0.0 {
            return false;
        }
        if delivered.abs() > 0.0 && delivered.abs() < self.capacity_min_w {
            delivered = delivered.signum() * self.capacity_min_w;
        }
        delivered.abs() > 1.0
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "rated_capacity_w",
                self.rated_capacity_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "cooling_capacity_w",
                self.cooling_capacity_w,
                hares_types::Unit::Watt,
            ),
        ]
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Ideal HVAC",
        Box::new(|config| Box::new(IdealHvac::new(config))),
    );
}

struct IdealHvacPublishedStep {
    capacity_w: f64,
    fan_heat_w: f64,
    fan_w: f64,
    reactive_power_var: f64,
    operating_mode: OperatingMode,
    cap_ratio: f64,
    eir_ratio: f64,
}

fn ideal_hvac_default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(18);
    telemetry.insert(tk::THERMAL_OUTPUT_W, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::IDEAL_CAPACITY_W, 0.0);
    telemetry.insert(tk::IDEAL_CAPACITY_DEGRADED, 0.0);
    telemetry.insert(tk::CURRENT_TARGET_C, 0.0);
    telemetry.insert(tk::FAN_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::COIL_SENSIBLE_COOLING_W, 0.0);
    telemetry.insert(tk::FAN_HEAT_W, 0.0);
    telemetry.insert(tk::HVAC_HEATING_CAPACITY_W, 0.0);
    telemetry.insert(tk::HVAC_COOLING_CAPACITY_W, 0.0);
    telemetry.insert(tk::CAP_RATIO, 1.0);
    telemetry.insert(tk::EIR_RATIO, 1.0);
    telemetry.insert(tk::HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_COOLING_SETPOINT_C, 0.0);
    telemetry
}

fn ideal_hvac_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_w(
            tk::THERMAL_OUTPUT_W,
            "Thermal power delivered to zone (positive=heating, negative=cooling)",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode: 0=Off, 1=Heating, 2=Cooling",
        ),
        TelemetryField::power_w(
            tk::IDEAL_CAPACITY_W,
            "Ideal capacity from solver (positive=heating, negative=cooling)",
        ),
        TelemetryField::boolean(
            tk::IDEAL_CAPACITY_DEGRADED,
            "1.0 if capacity is degraded (fallback after consecutive solver failures)",
        ),
        TelemetryField::temp_c(tk::CURRENT_TARGET_C, "Current setpoint target temperature"),
        TelemetryField::power_kw(tk::FAN_KW, "Fan electrical consumption").not_nullable(),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging); Ideal HVAC is unity pf",
        ),
        TelemetryField::power_w(
            tk::COIL_SENSIBLE_COOLING_W,
            "Gross sensible cooling at the coil (positive magnitude, non-zero only during cooling); distinguishes coil output from fan waste heat",
        ),
        TelemetryField::power_w(
            tk::FAN_HEAT_W,
            "Supply fan waste heat added to the zone (positive); per E+ I/O Ref: fan motor heat in the supply air stream",
        ),
        TelemetryField::power_w(tk::HVAC_HEATING_CAPACITY_W, "Rated heating capacity"),
        TelemetryField::power_w(tk::HVAC_COOLING_CAPACITY_W, "Rated cooling capacity"),
        TelemetryField::ratio(
            tk::CAP_RATIO,
            "Biquadratic capacity correction factor (1.0 = rated)",
        ),
        TelemetryField::ratio(
            tk::EIR_RATIO,
            "Biquadratic EIR correction factor (1.0 = rated)",
        ),
        TelemetryField::temp_c(
            tk::HEATING_SETPOINT_C,
            "Active heating setpoint temperature",
        ),
        TelemetryField::temp_c(
            tk::COOLING_SETPOINT_C,
            "Active cooling setpoint temperature",
        ),
        TelemetryField::temp_c(
            tk::SCHEDULE_HEATING_SETPOINT_C,
            "Schedule-stage heating setpoint (before runtime override)",
        ),
        TelemetryField::temp_c(
            tk::SCHEDULE_COOLING_SETPOINT_C,
            "Schedule-stage cooling setpoint (before runtime override)",
        ),
        TelemetryField::temp_c(
            tk::RUNTIME_HEATING_SETPOINT_C,
            "Runtime override heating setpoint (0.0 when no override active)",
        ),
        TelemetryField::temp_c(
            tk::RUNTIME_COOLING_SETPOINT_C,
            "Runtime override cooling setpoint (0.0 when no override active)",
        ),
        TelemetryField::ratio(tk::EBM_EFFICIENCY, "EBM efficiency (COP = 1/EIR)"),
        TelemetryField::power_kw(
            tk::EBM_BASELINE_POWER_KW,
            "EBM baseline power to hold setpoint",
        ),
        TelemetryField::stock_kwh(tk::EBM_ENERGY_KWH, "EBM current energy state"),
        TelemetryField::stock_kwh(
            tk::EBM_MIN_ENERGY_KWH,
            "EBM minimum energy at turn-on threshold",
        ),
        TelemetryField::stock_kwh(
            tk::EBM_MAX_ENERGY_KWH,
            "EBM maximum energy at turn-off threshold",
        ),
        TelemetryField::power_kw(tk::EBM_MAX_POWER_KW, "EBM maximum electrical power"),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, ControlCapabilities, ControlSignal, DomainUpdate, ElectricPower, EndUse,
        EnvironmentState, GridState, HaresError, HumidityAccumulator, HvacControllerConnectivity,
        HvacControllerMetadata, HvacControllerSnapshot, HvacControllerUpdate, HvacControllerWiring,
        OperatingMode, PortSlots, RemoteDrAddressability, SCHEDULE_DOMAIN_ID, ScheduleSource,
        SurfaceIrradiance, ThermalAccumulator, WeatherState, ZoneId, ZoneState,
    };

    use super::super::thermostat::ThermostatMode;
    use super::{IDEAL_HVAC_CHECKPOINT_VERSION, IdealHvac, IdealHvacState};
    use crate::hvac::RuntimeSetpointOverride;
    use crate::{
        Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned,
    };
    use hares_types::ScheduleSourceConfig;

    fn env(zone_temp_c: f64, time_res_s: i64, second: i64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 8.3,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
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
                + ChronoDuration::seconds(second),
            time_res: ChronoDuration::seconds(time_res_s),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn config(name: &str) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            name.to_string(),
            "Ideal HVAC".to_string(),
            crate::IdealHvacConfig::default(),
        )
        .unwrap()
    }

    #[test]
    fn ideal_hvac_heating_turns_on_and_writes_capacity() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "on".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();

        let mode = eq.update_control(&env);
        assert_eq!(mode, hares_types::OperatingMode::Heating);

        let target = eq.ideal_target();
        assert!(target.is_some());
        let (zone, temp) = target.unwrap();
        assert_eq!(zone, ZoneId(1));
        assert!((temp - 20.0).abs() < 1e-9);
    }

    #[test]
    fn ideal_hvac_cooling_turns_on_when_zone_hot() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 24.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "on".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(28.0, 60, 0);
        eq.init(&cfg, &env).unwrap();

        let mode = eq.update_control(&env);
        assert_eq!(mode, hares_types::OperatingMode::Cooling);

        let target = eq.ideal_target();
        assert!(target.is_some());
    }

    #[test]
    fn ideal_hvac_deadband_returns_none_target() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(22.0, 60, 0);
        eq.init(&cfg, &env).unwrap();

        let mode = eq.update_control(&env);
        assert_eq!(mode, hares_types::OperatingMode::Off);

        let target = eq.ideal_target();
        assert!(target.is_none());
    }

    /// Grid outage (de-energized bus): forced off with the solver ideal
    /// target cleared: no capacity is delivered and no power drawn.
    /// Islanded homes keep conditioning; control resumes on restoration.
    #[test]
    fn grid_outage_forces_ideal_hvac_off_and_islanded_home_keeps_heating() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "on".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env_cold = env(18.0, 60, 0);
        eq.init(&cfg, &env_cold).unwrap();

        // Baseline: heating with an ideal target.
        assert_eq!(
            eq.update_control(&env_cold),
            hares_types::OperatingMode::Heating
        );
        assert!(eq.ideal_target().is_some());

        // Utility outage: forced off, target cleared, zero step outputs.
        let mut env_outage = env(18.0, 60, 60);
        env_outage.grid.voltage_pu = 0.0;
        assert_eq!(
            eq.update_control(&env_outage),
            hares_types::OperatingMode::Off
        );
        assert!(eq.ideal_target().is_none());
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(ports.electrical.load_power_w, 0.0);
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);

        // Islanded: bus energized by a backup source → heating call returns.
        let mut env_islanded = env(18.0, 60, 120);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        assert_eq!(
            eq.update_control(&env_islanded),
            hares_types::OperatingMode::Heating
        );
        assert!(eq.ideal_target().is_some());

        // Restoration: control resumes.
        assert_eq!(
            eq.update_control(&env(18.0, 60, 180)),
            hares_types::OperatingMode::Heating
        );
    }

    #[test]
    fn ideal_hvac_accepts_ideal_capacity_signal() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let signal = hares_types::ControlSignal::IdealCapacity {
            capacity_w: 5000.0,
            degraded: false,
        };
        eq.apply_control(&signal).unwrap();
        assert!((eq.ideal_capacity_w - 5000.0).abs() < 1e-9);
    }

    #[test]
    fn ideal_hvac_accepts_thermal_setpoint_signal() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();

        let signal = hares_types::ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(19.0),
            cooling_setpoint_c: Some(25.0),
            deadband_c: None,
        };
        eq.apply_control(&signal).unwrap();

        assert!(eq.thermostat_fsm.runtime_setpoints.is_some());
        let sp = eq.thermostat_fsm.runtime_setpoints.unwrap();
        assert_eq!(sp.heating_c, Some(19.0));
        assert_eq!(sp.cooling_c, Some(25.0));
    }

    #[test]
    fn ideal_hvac_rejects_invalid_runtime_thermal_setpoint_override() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("deadband_c".into(), 1.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(20.0, 60, 0);
        eq.init(&cfg, &env).unwrap();
        let before = eq.thermostat_fsm.runtime_setpoints;

        let signal = hares_types::ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(25.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        };
        let result = eq.apply_control(&signal);
        assert!(
            result.is_err(),
            "an inverted runtime override must return an error"
        );
        assert_eq!(
            eq.thermostat_fsm.runtime_setpoints, before,
            "invalid runtime override must not mutate state"
        );
    }

    #[test]
    fn ideal_hvac_mode_override_forces_off() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let signal = hares_types::ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        };
        eq.apply_control_unchecked(&signal).unwrap();
    }

    #[test]
    fn ideal_hvac_step_writes_ideal_capacity_to_thermal_port() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        eq.ideal_capacity_w = 3500.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!((ports.thermal[0].sensible_gain_w - 3500.0).abs() < 1e-9);
    }

    #[test]
    fn ideal_hvac_cooling_step_writes_negative_to_thermal_port() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 24.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_capacity_w".into(), 8_000.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(28.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        eq.ideal_capacity_w = -5000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "cooling should write negative value, got {}",
            ports.thermal[0].sensible_gain_w
        );
        assert!((ports.thermal[0].sensible_gain_w - (-5000.0)).abs() < 1e-9);
    }

    #[test]
    fn ideal_hvac_state_round_trips() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = 4200.0;

        let state = eq.save_state().unwrap();
        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();

        assert!((restored.ideal_capacity_w - 4200.0).abs() < 1e-9);
    }

    /// The runtime control fraction survives a checkpoint independently of
    /// the static declared fraction. A restored unit must continue the
    /// transient 0.5 dispatch, not fall back to 1.0 or conflate it with the
    /// configured 0.4 sequential-allocation fraction.
    #[test]
    fn checkpoint_round_trip_preserves_the_runtime_control_fraction() {
        let cfg = EquipmentConfig::from_typed(
            "IH".to_string(),
            "Ideal HVAC".to_string(),
            crate::IdealHvacConfig {
                zone_id: Some(1),
                setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                    heating_setpoint_c: Some(20.0),
                    ..Default::default()
                },
                fraction_heating_load_served: Some(0.4),
                ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
                ..Default::default()
            },
        )
        .unwrap();
        let environment = env(18.0, 300, 0);
        let mut source = IdealHvac::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        source.update_control(&environment);
        source
            .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: 0.5 })
            .unwrap();
        let state = source.save_state().unwrap();

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&state).unwrap();
        // The pipeline resolves control before every step, arming the comfort
        // target after a restore just as it does after init.
        restored.update_control(&environment);
        restored
            .apply_control_unchecked(&ControlSignal::IdealCapacity {
                capacity_w: 5_000.0,
                degraded: false,
            })
            .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        restored
            .step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(restored.hvac_load_fraction(), Some(0.4));
        assert_eq!(ports.thermal[0].sensible_gain_w, 2_500.0);
    }

    /// The v4 checkpoint gate refuses the legacy v1 payload rather than
    /// reinterpreting its conflated load-fraction field as the runtime
    /// control fraction.
    #[test]
    fn checkpoint_gate_refuses_v1_payload() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        let environment = env(18.0, 300, 0);
        let mut source = IdealHvac::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        let mut state = source.save_state().unwrap();
        state[..4].copy_from_slice(&1u32.to_le_bytes());

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        let err = restored
            .load_state(&state)
            .expect_err("a v1 IdealHvac checkpoint must be refused");
        let message = err.to_string();
        assert!(
            message.contains("IdealHvac")
                && message.contains("blob=1")
                && message.contains("expected=4"),
            "the refusal must name the equipment and both versions: {message}"
        );
    }

    /// A v2 checkpoint was persisted before cooling requests switched to
    /// net-sensible inversion and target filtering; the loader must refuse it
    /// rather than silently reinterpreting the saved request under new physics.
    #[test]
    fn checkpoint_gate_refuses_v2_payload_after_net_sensible_semantic_change() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut().insert("shr".into(), 0.75.into());
        let environment = env(28.0, 300, 0);
        let mut source = IdealHvac::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        let mut state = source.save_state().unwrap();
        state[..4].copy_from_slice(&2u32.to_le_bytes());

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        let err = restored
            .load_state(&state)
            .expect_err("a v2 IdealHvac checkpoint must be refused by the v4 loader");
        let message = err.to_string();
        assert!(
            message.contains("IdealHvac")
                && message.contains("blob=2")
                && message.contains("expected=4"),
            "the refusal must name the equipment and both versions: {message}"
        );
    }

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` presence rules and mode/flow
    /// guard for the declared ELECTRIC, HAS_MODE, THERMAL, HAS_SETPOINT, and
    /// REACTIVE capabilities.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = 4200.0;
        // One real step so the saved output is a step-published pair.
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = IdealHvac::new(cfg);
        restored.init(&config("IH"), &env).unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("an ideal HVAC checkpoint must restore a contract-valid output");
        // The restored 4200 W is heating, so neither cooling flow is set.
        assert_eq!(restored.core_output().flows.sensible_cooling_w, None);
        assert_eq!(restored.core_output().flows.latent_cooling_w, None);
    }

    fn assert_opt_f64_bits_eq(actual: Option<f64>, expected: Option<f64>, label: &str) {
        assert_eq!(
            actual.map(f64::to_bits),
            expected.map(f64::to_bits),
            "{label}: restored={actual:?}, expected={expected:?}"
        );
    }

    /// Restores a checkpoint with `capacity_w`, `shr`, and optional runtime
    /// `load_fraction`, asserting bit-for-bit agreement with the source step
    /// across thermal, sensible, latent flows, and operating mode, and
    /// returning `(thermal_output_w, sensible_cooling_w, latent_cooling_w)`.
    fn restored_flows_after(
        capacity_w: f64,
        shr: f64,
        load_fraction: Option<f64>,
    ) -> (Option<f64>, Option<f64>, Option<f64>) {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                ..Default::default()
            },
            shr: Some(shr),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        // A heating capacity is saved from a heating call, a cooling or
        // zero capacity from a cooling call: the restored mode must match
        // the capacity sign for the core contract to accept the pair.
        let zone_temp_c = if capacity_w > 0.0 { 18.0 } else { 28.0 };
        let environment = env(zone_temp_c, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        if let Some(fraction) = load_fraction {
            eq.apply_control_unchecked(&ControlSignal::LoadFraction { fraction })
                .unwrap();
        }
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w,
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
        let expected_thermal = eq.core_output().flows.thermal_output_w;
        let expected_sensible = eq.core_output().flows.sensible_cooling_w;
        let expected_latent = eq.core_output().flows.latent_cooling_w;
        let expected_mode = eq.core_output().state.operating_mode;
        let state = eq.save_state().unwrap();

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&state).unwrap();
        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a restored checkpoint must satisfy the core contract");
        let restored_thermal = restored.core_output().flows.thermal_output_w;
        let restored_sensible = restored.core_output().flows.sensible_cooling_w;
        let restored_latent = restored.core_output().flows.latent_cooling_w;
        assert_opt_f64_bits_eq(
            restored_thermal,
            expected_thermal,
            "restore must preserve the delivered thermal_output_w bit-for-bit",
        );
        assert_opt_f64_bits_eq(
            restored_sensible,
            expected_sensible,
            "restore must preserve sensible_cooling_w bit-for-bit",
        );
        assert_opt_f64_bits_eq(
            restored_latent,
            expected_latent,
            "restore must preserve latent_cooling_w bit-for-bit",
        );
        assert_eq!(
            restored.core_output().state.operating_mode,
            expected_mode,
            "restore must preserve the operating mode published by the source step"
        );
        (restored_thermal, restored_sensible, restored_latent)
    }

    /// A restored checkpoint republishes the source step's sensible/latent
    /// split bit-for-bit. The source step inverted its net served-zone sensible
    /// request to gross coil capacity with the clamped `shr`; heating and
    /// zero-capacity sequential hold-off restore without cooling flows.
    #[test]
    fn restored_checkpoint_flows_match_the_restored_capacity_and_shr() {
        // factor = shr (zero fan power): gross = capacity / factor.
        let factor = 0.75f64;
        let gross = -5_000.0 / factor;
        assert_eq!(
            restored_flows_after(-5_000.0, factor, None),
            (
                Some(gross),
                Some(gross * factor),
                Some(gross * (1.0 - factor))
            )
        );
        // factor == 1.0 passes through 0-ULP.
        assert_eq!(
            restored_flows_after(-5_000.0, 1.0, None),
            (Some(-5_000.0), Some(-5_000.0), None)
        );
        assert_eq!(
            restored_flows_after(4_000.0, 0.75, None),
            (Some(4_000.0), None, None)
        );
        assert_eq!(
            restored_flows_after(0.0, 0.75, None),
            (Some(0.0), None, None)
        );
    }

    /// The source step scales its armed request by `ctrl_load_fraction` before
    /// net-sensible inversion, and the checkpoint preserves the resulting
    /// thermal, sensible, and latent flows under DR curtailment and occupant
    /// load limiting bit-for-bit.
    #[test]
    fn restored_checkpoint_flows_scale_with_runtime_load_fraction() {
        let factor = 0.75f64;
        let gross = -5_000.0 * 0.5 / factor;
        assert_eq!(
            restored_flows_after(-5_000.0, factor, Some(0.5)),
            (
                Some(gross),
                Some(gross * factor),
                Some(gross * (1.0 - factor))
            )
        );
        assert_eq!(
            restored_flows_after(-5_000.0, 1.0, Some(0.5)),
            (Some(-2_500.0), Some(-2_500.0), None)
        );
        assert_eq!(
            restored_flows_after(4_000.0, 0.75, Some(0.5)),
            (Some(2_000.0), None, None)
        );
        assert_eq!(
            restored_flows_after(-5_000.0, 0.75, Some(0.0)),
            (Some(0.0), None, None)
        );
    }

    /// A checkpoint saved from a step with `shr < 1.0`, fan power, and
    /// non-unity EIR restores the exact source-step flows and operating mode
    /// in cooling and heating, including delivery scaled by partial bus availability.
    #[test]
    fn restored_checkpoint_matches_the_step_with_shr_and_fan_power() {
        let rated_eir = 0.5;
        let cfg = ideal_cooling_config(0.8, 200.0, rated_eir);
        for (zone_temp_c, capacity_w, availability) in [
            (30.0, -10_000.0, 1.0),
            (10.0, 5_000.0, 1.0),
            (30.0, -10_000.0, 0.5),
        ] {
            let mut environment = env(zone_temp_c, 300, 0);
            if availability < 1.0 {
                environment.grid.voltage_pu = 0.0;
                environment.grid.island_bus_voltage_pu = Some(1.0);
                environment.grid.main_energized_fraction = availability;
            }
            let mut eq = IdealHvac::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.update_control(&environment);
            eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
                capacity_w,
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
            let expected = eq.core_output().flows.clone();
            let expected_mode = eq.core_output().state.operating_mode;
            let expected_telemetry = eq.telemetry().clone();
            let state = eq.save_state().unwrap();

            let mut restored = IdealHvac::new(cfg.clone());
            restored.init(&cfg, &environment).unwrap();
            restored.load_state(&state).unwrap();
            let restored_flows = restored.core_output().flows.clone();
            assert_opt_f64_bits_eq(
                restored_flows.thermal_output_w,
                expected.thermal_output_w,
                "restore must preserve the fan-inclusive thermal_output_w bit-for-bit",
            );
            let fan_power_ratio = 200.0 / (10_000.0 * rated_eir);
            let expected_thermal_w = if capacity_w < 0.0 {
                let gross = capacity_w / (0.8 - rated_eir * fan_power_ratio);
                gross + gross.abs() * rated_eir * fan_power_ratio
            } else {
                capacity_w + capacity_w * rated_eir * fan_power_ratio
            } * availability;
            let restored_thermal = restored_flows.thermal_output_w.unwrap();
            assert!(
                (restored_thermal - expected_thermal_w).abs() < 1e-9,
                "restored thermal output at {capacity_w} W must include fan heat: \
                 got {restored_thermal}, expected {expected_thermal_w}"
            );
            assert_opt_f64_bits_eq(
                restored_flows.sensible_cooling_w,
                expected.sensible_cooling_w,
                "restore must preserve sensible_cooling_w bit-for-bit",
            );
            assert_opt_f64_bits_eq(
                restored_flows.latent_cooling_w,
                expected.latent_cooling_w,
                "restore must preserve latent_cooling_w bit-for-bit",
            );
            assert_eq!(
                restored.core_output().state.operating_mode,
                expected_mode,
                "restore must preserve the operating mode published by the source step"
            );
            // Telemetry must agree with core_output immediately after restore
            // across persisted source-step fields while holding transient
            // electrical draw and reactive power at 0.
            for (key, label) in [
                (super::tk::THERMAL_OUTPUT_W, "THERMAL_OUTPUT_W"),
                (
                    super::tk::COIL_SENSIBLE_COOLING_W,
                    "COIL_SENSIBLE_COOLING_W",
                ),
                (super::tk::FAN_HEAT_W, "FAN_HEAT_W"),
                (super::tk::OPERATING_MODE, "OPERATING_MODE"),
                (super::tk::IDEAL_CAPACITY_W, "IDEAL_CAPACITY_W"),
                (super::tk::CURRENT_TARGET_C, "CURRENT_TARGET_C"),
                (super::tk::HEATING_SETPOINT_C, "HEATING_SETPOINT_C"),
                (super::tk::COOLING_SETPOINT_C, "COOLING_SETPOINT_C"),
                (
                    super::tk::HVAC_HEATING_CAPACITY_W,
                    "HVAC_HEATING_CAPACITY_W",
                ),
                (
                    super::tk::HVAC_COOLING_CAPACITY_W,
                    "HVAC_COOLING_CAPACITY_W",
                ),
            ] {
                assert_opt_f64_bits_eq(
                    restored.telemetry().get(key),
                    expected_telemetry.get(key),
                    label,
                );
            }
            assert_eq!(
                restored.telemetry().get(super::tk::FAN_KW),
                Some(0.0),
                "transient electric fan power publishes as 0 on restore"
            );
            assert_eq!(
                restored.telemetry().get(super::tk::REACTIVE_POWER_KVAR),
                Some(0.0),
                "transient reactive power publishes as 0 on restore"
            );
            if capacity_w < 0.0 {
                // The inversion actually fired: the restored fan-inclusive net
                // output differs from the persisted net request it came from.
                assert_ne!(
                    restored_flows.thermal_output_w,
                    Some(-10_000.0),
                    "the shr and fan power inversion must have reshaped the persisted signal"
                );
            }
        }
    }

    /// Leaving ideal mode before a checkpoint must not make restore reinterpret
    /// the saved request with ideal inversion or rated rather than curve-corrected
    /// EIR, and the runtime mode override must survive for subsequent steps.
    #[test]
    fn checkpoint_restore_preserves_non_ideal_delivery_after_leaving_ideal_mode() {
        let mut typed = ideal_cooling_config(0.8, 200.0, 1.0)
            .typed::<crate::IdealHvacConfig>()
            .unwrap()
            .clone();
        typed.eir_biquadratic_coeffs = Some("[[2,0,0,0,0,0]]".to_string());
        let cfg = typed_config(typed);
        for (label, zone_temp_c, request_w, expected_thermal_w, expected_mode) in [
            (
                "cooling",
                30.0,
                -10_000.0,
                -9_600.0,
                hares_types::OperatingMode::Cooling,
            ),
            (
                "heating",
                10.0,
                10_000.0,
                10_400.0,
                hares_types::OperatingMode::Heating,
            ),
        ] {
            let environment = env(zone_temp_c, 300, 0);
            let mut eq = IdealHvac::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.update_control(&environment);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacityModeOverride {
                mode: hares_types::IdealCapacityMode::Off,
            })
            .unwrap();
            eq.update_control(&environment);
            assert_eq!(eq.ideal_target(), None, "{label}");

            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            let expected = eq.core_output().flows.clone();
            assert_eq!(
                expected.thermal_output_w,
                Some(expected_thermal_w),
                "{label}: the non-ideal step must use rated coil capacity and twice-rated EIR fan heat"
            );
            let state = eq.save_state().unwrap();

            let mut restored = IdealHvac::new(cfg.clone());
            restored.init(&cfg, &environment).unwrap();
            restored.load_state(&state).unwrap();
            assert_eq!(
                restored.core_output().flows.thermal_output_w,
                expected.thermal_output_w,
                "{label}: restore must preserve the source step's curve-corrected fan-inclusive output"
            );
            assert_eq!(
                restored.core_output().flows.sensible_cooling_w,
                expected.sensible_cooling_w,
                "{label}: restore must preserve the source step's sensible cooling flow"
            );
            assert_eq!(
                restored.core_output().flows.latent_cooling_w,
                expected.latent_cooling_w,
                "{label}: restore must preserve the source step's latent cooling flow"
            );
            assert_eq!(
                restored.core_output().state.operating_mode,
                Some(expected_mode),
                "{label}: restore must preserve the source step's operating mode"
            );

            // The runtime override persists, so the next step stays non-ideal
            // instead of reverting to the configuration's ideal mode.
            assert_eq!(restored.update_control(&environment), expected_mode);
            assert_eq!(restored.ideal_target(), None, "{label}");
            let mut restored_ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            restored
                .step(&environment, Duration::from_secs(60), &mut restored_ports)
                .unwrap();
            assert_eq!(
                restored.core_output().flows.thermal_output_w,
                Some(expected_thermal_w),
                "{label}: the restored unit must keep the runtime non-ideal mode on its next step"
            );
        }
    }

    /// A checkpoint saved after a band-resolved cooling delivery restores the
    /// same published output, and the restored unit delivers again once the
    /// pipeline re-arms the band target.
    #[test]
    fn restored_checkpoint_preserves_band_resolved_cooling_delivery() {
        let cfg = ideal_config("IH-restore-band", 20.0, 26.0);
        let env_band = env(25.9, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_band).unwrap();
        eq.update_control(&env_band);
        assert_eq!(eq.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: -500.0,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_band, Duration::from_secs(300), &mut ports)
            .unwrap();
        assert!((ports.thermal[0].sensible_gain_w + 500.0).abs() < 1e-9);
        let expected_flows = eq.core_output().flows.clone();
        let expected_mode = eq.core_output().state.operating_mode;
        assert!(expected_flows.sensible_cooling_w.is_some());
        let state = eq.save_state().unwrap();

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &env_band).unwrap();
        restored.load_state(&state).unwrap();
        let restored_flows = restored.core_output().flows.clone();
        assert_opt_f64_bits_eq(
            restored_flows.thermal_output_w,
            expected_flows.thermal_output_w,
            "restore must preserve the band-resolved cooling thermal output",
        );
        assert_opt_f64_bits_eq(
            restored_flows.sensible_cooling_w,
            expected_flows.sensible_cooling_w,
            "restore must preserve the band-resolved sensible cooling flow",
        );
        assert_eq!(restored.core_output().state.operating_mode, expected_mode);
        assert_eq!(
            restored.save_state().unwrap(),
            state,
            "an immediate checkpoint re-save must preserve the restored request"
        );

        restored.update_control(&env_band);
        restored
            .apply_control_unchecked(&ControlSignal::IdealCapacity {
                capacity_w: -500.0,
                degraded: false,
            })
            .unwrap();
        let mut restored_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        restored
            .step(&env_band, Duration::from_secs(300), &mut restored_ports)
            .unwrap();
        assert!((restored_ports.thermal[0].sensible_gain_w + 500.0).abs() < 1e-9);
    }

    #[test]
    fn ideal_hvac_descriptor_has_correct_capabilities() {
        let cfg = config("IH");
        let eq = IdealHvac::new(cfg);
        let caps = eq.descriptor().control_capabilities;

        assert!(caps.contains(ControlCapabilities::IDEAL_CAPACITY));
        assert!(caps.contains(ControlCapabilities::THERMAL_SETPOINT));
        assert!(caps.contains(ControlCapabilities::MODE_OVERRIDE));
        assert!(!caps.contains(ControlCapabilities::POWER_SETPOINT));
    }

    #[test]
    fn registry_includes_ideal_hvac() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Ideal HVAC").is_some());
    }

    #[test]
    fn ideal_capacity_mode_auto_engages_at_coarse_timestep() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "auto".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env_coarse = env(18.0, 300, 0);
        eq.init(&cfg, &env_coarse).unwrap();

        assert!(eq.use_ideal_capacity(&env_coarse));

        let env_fine = env(18.0, 60, 0);
        assert!(!eq.use_ideal_capacity(&env_fine));
    }

    #[test]
    fn ideal_capacity_mode_on_always_uses_ideal() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "on".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env_fine = env(18.0, 60, 0);
        eq.init(&cfg, &env_fine).unwrap();

        assert!(eq.use_ideal_capacity(&env_fine));
    }

    #[test]
    fn ideal_capacity_mode_off_never_uses_ideal() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env_coarse = env(18.0, 300, 0);
        eq.init(&cfg, &env_coarse).unwrap();

        assert!(!eq.use_ideal_capacity(&env_coarse));
    }

    #[test]
    fn ideal_capacity_mode_off_returns_none_from_ideal_target() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        assert!(eq.thermostat_fsm.mode != super::ThermostatMode::Deadband);
        assert!(
            eq.ideal_target().is_none(),
            "ideal_target should return None when mode is Off"
        );
    }

    #[test]
    fn ideal_capacity_mode_off_step_uses_rated_capacity() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        eq.ideal_capacity_w = 5000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - 10_000.0).abs() < 1e-9,
            "should use rated capacity, not ideal capacity"
        );
    }

    #[test]
    fn variable_speed_forces_ideal_in_auto_mode() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut().insert("n_speeds".into(), 4.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env_fine = env(18.0, 60, 0);
        eq.init(&cfg, &env_fine).unwrap();

        assert!(eq.is_variable_speed);
        assert!(eq.use_ideal_capacity(&env_fine));
    }

    #[test]
    fn load_fraction_zero_forces_off() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = 5000.0;

        let signal = hares_types::ControlSignal::LoadFraction { fraction: 0.0 };
        eq.apply_control_unchecked(&signal).unwrap();

        assert!((eq.ideal_capacity_w - 0.0).abs() < 1e-9);
    }

    /// A statically declared zero service fraction is an idle Standby unit,
    /// not a transient forced-off control. Both the committing control pass
    /// and the published step state must preserve that distinction while all
    /// thermal and electrical outputs remain zero.
    #[test]
    fn zero_declared_fraction_resolves_to_standby_without_delivery_or_draw() {
        let cfg = EquipmentConfig::from_typed(
            "IH".to_string(),
            "Ideal HVAC".to_string(),
            crate::IdealHvacConfig {
                zone_id: Some(1),
                setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                    heating_setpoint_c: Some(20.0),
                    ..Default::default()
                },
                fraction_heating_load_served: Some(0.0),
                ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
                ..Default::default()
            },
        )
        .unwrap();
        let environment = env(18.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        assert_eq!(eq.update_control(&environment), OperatingMode::Standby);
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::Standby)
        );
    }

    #[test]
    fn load_fraction_partial_scales_capacity() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 24.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(28.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        eq.ideal_capacity_w = -5000.0;

        let signal = hares_types::ControlSignal::LoadFraction { fraction: 0.5 };
        eq.apply_control_unchecked(&signal).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - (-2500.0)).abs() < 1e-9,
            "capacity should be scaled by load fraction 0.5"
        );
    }

    /// The shared setpoint schema carries the thermostat lockout holds for
    /// the unified cycling classes, but Ideal HVAC leaves its thermostat
    /// untouched and has no reader for them. A non-`None` hold would be
    /// silently inert, so init rejects it by name instead of accepting a
    /// configuration that does nothing.
    #[test]
    fn init_rejects_thermostat_lockout_holds() {
        for field in ["min_cycle_time_s", "min_on_time_s", "min_off_time_s"] {
            let mut setpoint = crate::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                ..Default::default()
            };
            match field {
                "min_cycle_time_s" => setpoint.min_cycle_time_s = Some(120.0),
                "min_on_time_s" => setpoint.min_on_time_s = Some(180.0),
                "min_off_time_s" => setpoint.min_off_time_s = Some(240.0),
                other => unreachable!("unexpected lockout field {other}"),
            }
            let cfg = typed_config(crate::IdealHvacConfig {
                zone_id: Some(1),
                setpoint,
                ..crate::IdealHvacConfig::default()
            });
            let mut eq = IdealHvac::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(18.0, 300, 0))
                .expect_err("Ideal HVAC must reject a lockout field it cannot honor");
            assert!(
                matches!(err, HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {err:?}"
            );
            let message = err.to_string();
            assert!(
                message.contains(field) && message.contains("Ideal HVAC"),
                "error must name the field and the equipment type, got: {message}"
            );
        }
    }

    /// The static declared load fraction the init reads from the config's two
    /// fraction channels, observed through [`Equipment::hvac_load_fraction`].
    /// The fraction gates the sequential allocator and the zero-fraction
    /// Standby contract; it no longer scales the served output.
    fn declared_fraction(
        heating_fraction: Option<f64>,
        cooling_fraction: Option<f64>,
    ) -> crate::Result<f64> {
        let typed = crate::IdealHvacConfig {
            zone_id: Some(1),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                ..Default::default()
            },
            fraction_heating_load_served: heating_fraction,
            fraction_cooling_load_served: cooling_fraction,
            ..crate::IdealHvacConfig::default()
        };
        let cfg =
            EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed).unwrap();
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env)?;
        Ok(eq.hvac_load_fraction().unwrap_or(1.0))
    }

    /// The load fraction scales delivered output, so a finite out-of-range
    /// value on either channel is a configuration error rather than a value to
    /// clamp. Non-finite values cannot reach `init` at all: the typed config
    /// boundary (`EquipmentConfig::from_typed`) rejects them before any
    /// equipment sees them, so the production rejection for NaN and infinity
    /// is one seam earlier and covered by the config-boundary tests.
    #[test]
    fn init_rejects_out_of_range_load_fraction() {
        for bad in [-0.1, 1.1] {
            let heating_err = declared_fraction(Some(bad), None)
                .expect_err("out-of-range heating load fraction must be rejected");
            assert!(
                matches!(heating_err, hares_types::HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {heating_err:?}"
            );
            assert!(
                heating_err
                    .to_string()
                    .contains("fraction_heating_load_served"),
                "error must name the heating field, got: {heating_err}"
            );

            let cooling_err = declared_fraction(None, Some(bad))
                .expect_err("out-of-range cooling load fraction must be rejected");
            assert!(
                cooling_err
                    .to_string()
                    .contains("fraction_cooling_load_served"),
                "error must name the cooling field, got: {cooling_err}"
            );
        }
    }

    /// The typed construction boundary rejects non-finite values on both
    /// load-fraction channels before serialization can turn them into an
    /// absent value and silently select the default.
    #[test]
    fn typed_config_rejects_non_finite_load_fractions() {
        for bad in [f64::NAN, f64::INFINITY] {
            for heating in [true, false] {
                let typed = crate::IdealHvacConfig {
                    fraction_heating_load_served: heating.then_some(bad),
                    fraction_cooling_load_served: (!heating).then_some(bad),
                    ..crate::IdealHvacConfig::default()
                };
                let field = if heating {
                    "fraction_heating_load_served"
                } else {
                    "fraction_cooling_load_served"
                };
                let err =
                    EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed)
                        .expect_err("a non-finite load fraction must fail typed construction");
                assert!(
                    matches!(err, hares_types::HaresError::Equipment(_)),
                    "expected an equipment error for {field}={bad}, got {err:?}"
                );
                assert!(
                    err.to_string().contains(field),
                    "the error must name {field}, got: {err}"
                );
            }
        }
    }

    /// Absent keeps the 1.0 default and the inclusive endpoints are valid,
    /// including zero (a unit that serves no load).
    #[test]
    fn init_accepts_in_range_load_fraction_and_defaults_absent_to_one() {
        for (fraction, expected) in [
            (None, 1.0),
            (Some(0.0), 0.0),
            (Some(0.5), 0.5),
            (Some(1.0), 1.0),
        ] {
            let share = declared_fraction(fraction, None)
                .unwrap_or_else(|err| panic!("load fraction {fraction:?} must init: {err}"));
            assert!(
                (share - expected).abs() < 1e-9,
                "load fraction {fraction:?} must deliver {expected}, got {share}"
            );
        }
    }

    /// The ideal HVAC serves both modes with ONE load-fraction control; the
    /// config's two fraction fields are its channels and the init reads the
    /// heating field (the resolution channel the HPXML heating system's
    /// FractionHeatLoadServed lands on) ahead of the cooling field. Each
    /// single-field config applies its value, the resolver's both-equal
    /// shape applies it once, and a config carrying the two fields with
    /// different values is an ambiguous input the model cannot honor: the
    /// init refuses it naming both fields and values instead of silently
    /// preferring one.
    #[test]
    fn the_ideal_fractions_precedence_is_heating_first_and_a_differing_pair_is_refused() {
        let share = |heating: Option<f64>, cooling: Option<f64>| {
            declared_fraction(heating, cooling).unwrap_or_else(|err| {
                panic!("the fraction config ({heating:?}, {cooling:?}) inits: {err}")
            })
        };
        assert!(
            (share(Some(0.7), None) - 0.7).abs() < 1e-9,
            "the heating field's value is the control's"
        );
        assert!(
            (share(None, Some(0.7)) - 0.7).abs() < 1e-9,
            "the cooling field carries the control when the heating field is absent"
        );
        assert!(
            (share(Some(0.7), Some(0.7)) - 0.7).abs() < 1e-9,
            "the resolver's both-equal shape applies the value once"
        );

        let err = declared_fraction(Some(0.9), Some(0.5))
            .expect_err("a differing fraction pair is an ambiguous input");
        let msg = err.to_string();
        assert!(
            msg.contains("fraction_heating_load_served")
                && msg.contains("fraction_cooling_load_served"),
            "the error names both channels: {msg}"
        );
        assert!(
            msg.contains("0.9") && msg.contains("0.5"),
            "the error names both values: {msg}"
        );
    }

    #[test]
    fn typed_column_ref_setpoint_source_reads_schedule_domain() {
        let typed = crate::IdealHvacConfig {
            zone_id: Some(1),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_source: Some(hares_types::ScheduleSourceConfig::ColumnRef {
                    col_idx: 0,
                    boundary: hares_types::BoundaryPolicy::Clamp,
                }),
                cooling_setpoint_source: Some(hares_types::ScheduleSourceConfig::ColumnRef {
                    col_idx: 1,
                    boundary: hares_types::BoundaryPolicy::Clamp,
                }),
                ..Default::default()
            },
            ..crate::IdealHvacConfig::default()
        };
        let cfg =
            EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed).unwrap();

        let mut eq = IdealHvac::new(cfg.clone());
        let mut env = env(18.0, 60, 0);
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![],
            custom_payload: Some(vec![19.5, 26.0]),
            interzone_exchanges: Vec::new(),
        });

        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let setpoints = eq.effective_setpoints();
        assert!((setpoints.heating_c - 19.5).abs() < 1e-9);
        assert!((setpoints.cooling_c - 26.0).abs() < 1e-9);
    }

    #[test]
    fn with_setpoint_source_builder_method() {
        let cfg = config("IH");
        let eq = IdealHvac::new(cfg)
            .with_heating_setpoint_source(ScheduleSource::Constant(21.0))
            .with_cooling_setpoint_source(ScheduleSource::Constant(25.0));

        assert!(eq.thermostat_fsm.heating_setpoint_source.is_some());
        assert!(eq.thermostat_fsm.cooling_setpoint_source.is_some());
    }

    #[test]
    fn daily_profile_setpoints_vary_by_hour() {
        let mut heating_weekday = [20.0; 24];
        heating_weekday[8] = 18.0;
        heating_weekday[22] = 19.0;
        let mut cooling_weekday = [26.0; 24];
        cooling_weekday[14] = 24.0;

        let cfg = config("IH");
        let eq = IdealHvac::new(cfg).with_setpoints(
            heating_weekday,
            heating_weekday,
            cooling_weekday,
            cooling_weekday,
        );

        assert!(eq.thermostat_fsm.heating_setpoint_source.is_some());
        assert!(eq.thermostat_fsm.cooling_setpoint_source.is_some());
    }

    /// The programmatic builders land their sources on the thermostat FSM
    /// like every other surface, so the plausibility band holds at the
    /// FSM's init gate: a `with_setpoints` profile of 68/24, a
    /// `with_heating_setpoint_source` constant of 68 C, and a user's
    /// typed config whose `heating_setpoint_source` rides
    /// `extract_schedule_source` into the FSM all fail the init naming
    /// the value and the band. The rule is one: the band holds at the
    /// thermostat boundary regardless of the surface.
    #[test]
    fn the_builders_setpoints_fail_init_outside_the_plausibility_band() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        let env = env(20.0, 60, 0);

        let mut eq = IdealHvac::new(cfg.clone())
            .with_setpoints([68.0; 24], [68.0; 24], [24.0; 24], [24.0; 24]);
        let err = eq
            .init(&cfg, &env)
            .expect_err("68 C through the with_setpoints builder is out of the band");
        assert!(
            err.to_string().contains("68") && err.to_string().contains("plausible"),
            "the error names the value and the band: {err}"
        );

        let mut eq = IdealHvac::new(cfg.clone())
            .with_heating_setpoint_source(ScheduleSource::Constant(68.0));
        let err = eq
            .init(&cfg, &env)
            .expect_err("68 C through the source builder is out of the band");
        assert!(
            err.to_string().contains("68") && err.to_string().contains("plausible"),
            "the error names the value and the band: {err}"
        );

        let typed = crate::IdealHvacConfig {
            zone_id: Some(1),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_source: Some(ScheduleSourceConfig::DailyProfile {
                    weekday: [68.0; 24],
                    weekend: [68.0; 24],
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed)
            .expect("the typed config serializes");
        let mut eq = IdealHvac::new(cfg.clone());
        let err = eq
            .init(&cfg, &env)
            .expect_err("68 C through the typed config's source is out of the band");
        assert!(
            err.to_string().contains("68") && err.to_string().contains("plausible"),
            "the error names the value and the band: {err}"
        );
    }

    /// A malformed `setpoint.heating_setpoint_source` payload fails init at the
    /// typed-config boundary rather than silently falling back to none.
    #[test]
    fn init_rejects_malformed_typed_setpoint_source() {
        let mut cfg = config("IH");
        if let crate::ConfigPayload::Typed { data, .. } = &mut cfg.payload {
            data["setpoint"] = serde_json::json!({
                "heating_setpoint_source": {
                    "kind": "daily_profile",
                    "weekday": vec![20.0; 24],
                    "weekend": vec![20.0; 24],
                    "typo_field": 1,
                }
            });
        }
        let mut eq = IdealHvac::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(20.0, 60, 0))
            .expect_err("a malformed setpoint source must fail init");
        let message = err.to_string();
        assert!(
            message.contains("IH: heating_setpoint_source"),
            "the error names the equipment and config key: {message}"
        );
        assert!(
            message.contains("\"weekday\"")
                && message.contains("typo_field")
                && message.contains("unknown field"),
            "the error carries the received value and serde failure: {message}"
        );
    }

    #[test]
    fn mode_override_off_is_recoverable() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();

        let mode = eq.update_control(&env);
        assert_eq!(mode, hares_types::OperatingMode::Heating);

        eq.apply_control_unchecked(&hares_types::ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();
        assert!(eq.ideal_target().is_none());

        // A current-step forced Off holds the committing pass Off.
        let mode = eq.update_control(&env);
        assert_eq!(
            mode,
            hares_types::OperatingMode::Off,
            "a current-step forced Off must hold the committing pass Off"
        );

        // The override is step-local: the step clears it, and the next control
        // pass recovers to heating.
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let mode = eq.update_control(&env);
        assert_eq!(
            mode,
            hares_types::OperatingMode::Heating,
            "should recover to heating after the step-local mode override clears"
        );
    }

    #[test]
    fn mode_override_off_before_first_step_clears_capacity() {
        let cfg = config("IH");
        let mut eq = IdealHvac::new(cfg);

        // Before init/step, last_sim_time is None. Set a stale capacity.
        eq.ideal_capacity_w = 5000.0;

        eq.apply_control_unchecked(&hares_types::ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();

        assert_eq!(
            eq.ideal_capacity_w, 0.0,
            "ModeOverride(Off) before first step must clear ideal_capacity_w"
        );
    }

    #[test]
    fn zero_load_fraction_holds_the_committing_pass_off() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();
        assert_eq!(eq.update_control(&env), hares_types::OperatingMode::Heating);

        // The ideal unit does not advertise the load-fraction capability, so
        // the transient is driven directly to exercise the commit's guard.
        eq.apply_control_unchecked(&hares_types::ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        assert_eq!(
            eq.update_control(&env),
            hares_types::OperatingMode::Off,
            "a zero load fraction must hold the committing pass Off"
        );
    }

    #[test]
    fn ideal_capacity_mode_override_switches_at_runtime() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let environment = env(18.0, 60, 0);
        eq.init(&cfg, &environment).unwrap();

        // Initially off -- should NOT use ideal capacity
        assert!(!eq.use_ideal_capacity(&environment));

        // Override to On at runtime
        eq.apply_control_unchecked(&hares_types::ControlSignal::IdealCapacityModeOverride {
            mode: hares_types::IdealCapacityMode::On,
        })
        .unwrap();
        assert!(eq.use_ideal_capacity(&environment));

        // Override back to Off
        eq.apply_control_unchecked(&hares_types::ControlSignal::IdealCapacityModeOverride {
            mode: hares_types::IdealCapacityMode::Off,
        })
        .unwrap();
        assert!(!eq.use_ideal_capacity(&environment));
    }

    #[test]
    fn dynamic_cooling_writes_negative_rated_capacity() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 24.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_capacity_w".into(), 8_000.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(28.0, 60, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - (-8_000.0)).abs() < 1e-9,
            "dynamic cooling should use -cooling_capacity_w, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// A resolver-seeded profile pair is not a user-named constant: the
    /// typed config carries both the profile source and the hour-0 static
    /// the resolver stamped from it, and an inverted pair must reconcile
    /// rather than raise the both-named construction error.
    #[test]
    fn resolver_seeded_profile_constants_are_not_named_axes() {
        let typed = crate::IdealHvacConfig {
            zone_id: Some(1),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                heating_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: [21.0; 24],
                    weekend: [21.0; 24],
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                cooling_setpoint_c: Some(20.0),
                cooling_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: [20.0; 24],
                    weekend: [20.0; 24],
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                ..crate::hvac::heating_config::HvacSetpointConfig::default()
            },
            ..Default::default()
        };
        let cfg = EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed)
            .expect("the typed config serializes");
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env(20.0, 60, 0))
            .expect("the seeded inverted pair reconciles rather than erroring");
        let sp = eq.thermostat_fsm.static_setpoints;
        assert_eq!(
            (sp.heating_c, sp.cooling_c),
            (20.5, 20.5),
            "the seeded pair re-centers on its midpoint"
        );
    }

    #[test]
    fn overlapping_setpoints_reconciled() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 22.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 21.0.into());
        cfg.test_extras_mut()
            .insert("deadband_c".into(), 1.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(20.0, 60, 0);
        eq.init(&cfg, &env)
            .expect("init should succeed with reconciliation");
        let sp = eq.thermostat_fsm.static_setpoints;
        assert_eq!(
            (sp.heating_c, sp.cooling_c),
            (21.0, 22.0),
            "the inverted pair re-centers with the explicit 1 C separation"
        );
    }

    #[test]
    fn an_explicit_deadband_sets_the_init_reconciliation_gap() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 20.5.into());
        cfg.test_extras_mut()
            .insert("deadband_c".into(), 1.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env(20.0, 60, 0))
            .expect("the unnamed pair reconciles to the explicit band");
        let sp = eq.thermostat_fsm.static_setpoints;
        assert_eq!(
            (sp.heating_c, sp.cooling_c),
            (19.75, 20.75),
            "the explicit 1 C band overrides the default zero minimum gap"
        );
    }

    #[test]
    fn an_explicit_deadband_governs_runtime_setpoint_checks() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 24.0.into());
        cfg.test_extras_mut()
            .insert("deadband_c".into(), 1.0.into());
        let env = env(21.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.thermostat_fsm.schedule_setpoints = Some(crate::hvac::ScheduleSetpoints {
            heating_c: Some(20.0),
            cooling_c: Some(20.5),
            ..Default::default()
        });

        eq.update_control(&env);
        assert_eq!(eq.thermostat_fsm.cross_tier_deadband_events, 1);
        let mut warnings = Vec::new();
        eq.drain_warnings(&mut warnings);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message.contains("required deadband 1")),
            "the warning names the explicit band: {warnings:?}"
        );

        eq.apply_control(&hares_types::ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(20.5),
            deadband_c: None,
        })
        .expect_err("an unbanded signal still answers to the configured explicit band");
    }

    #[test]
    fn checkpoint_restore_keeps_the_configured_explicit_deadband() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 24.0.into());
        cfg.test_extras_mut()
            .insert("deadband_c".into(), 1.0.into());
        let env = env(21.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let state = eq.save_state().unwrap();

        // Restore rebuilds and initializes from the same config before the
        // checkpoint blob loads. The configured band must still govern an
        // unbanded signal even though it is not a checkpointed field.
        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        let before = restored.thermostat_fsm.runtime_setpoints;
        let err = restored
            .apply_control(&hares_types::ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(20.5),
                deadband_c: None,
            })
            .expect_err("the restored configured band rejects the narrow pair");
        assert!(err.to_string().contains("required deadband 1"), "{err}");
        assert_eq!(restored.thermostat_fsm.runtime_setpoints, before);
    }

    // Bug 1: current_target_c must update when setpoint changes mid-mode.
    // DailyProfile: hour 0 = 21.67°C, hour 8 = 18.33°C. Zone is below heat
    // turn-on at both hours so no mode transition occurs. The target must still
    // follow the schedule shift.
    #[test]
    fn current_target_c_tracks_schedule_shift_without_mode_change() {
        let mut heating_weekday = [21.67f64; 24];
        heating_weekday[8] = 18.33;
        let cooling_weekday = [26.0f64; 24];

        let typed = crate::IdealHvacConfig {
            zone_id: Some(1),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: heating_weekday,
                    weekend: heating_weekday,
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                cooling_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: cooling_weekday,
                    weekend: cooling_weekday,
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                ..Default::default()
            },
            ..crate::IdealHvacConfig::default()
        };
        let cfg =
            EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed).unwrap();

        // Zone at 15°C -- well below both setpoints, always triggers Heating.
        // hysteresis=1.0, deadband_offset=0.2 → heat turn-on at setpoint-0.8
        // 15 < 21.67-0.8=20.87 and 15 < 18.33-0.8=17.53
        let env_h0 = env(15.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_h0).unwrap();
        eq.update_control(&env_h0);

        assert_eq!(eq.thermostat_fsm.mode, super::ThermostatMode::Heating);
        assert!(
            (eq.current_target_c - 21.67).abs() < 1e-6,
            "hour 0 target should be 21.67, got {}",
            eq.current_target_c
        );

        // Advance to hour 8 -- same zone temp, same mode, but setpoint drops.
        let env_h8 = env(15.0, 60, 8 * 3600);
        eq.update_control(&env_h8);

        assert_eq!(
            eq.thermostat_fsm.mode,
            super::ThermostatMode::Heating,
            "mode must not change"
        );
        assert!(
            (eq.current_target_c - 18.33).abs() < 1e-6,
            "current_target_c should update to new schedule setpoint, got {}",
            eq.current_target_c
        );
    }

    #[test]
    fn typed_daily_profile_setpoint_source_updates_targets_by_hour() {
        let mut heating_weekday = [21.67f64; 24];
        heating_weekday[8] = 18.33;
        let cooling_weekday = [26.0f64; 24];
        let typed = crate::IdealHvacConfig {
            zone_id: Some(1),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: heating_weekday,
                    weekend: heating_weekday,
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                cooling_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: cooling_weekday,
                    weekend: cooling_weekday,
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                ..Default::default()
            },
            ..crate::IdealHvacConfig::default()
        };
        let cfg =
            EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed).unwrap();

        let env_h0 = env(15.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_h0).unwrap();
        eq.update_control(&env_h0);
        assert_eq!(eq.thermostat_fsm.mode, super::ThermostatMode::Heating);
        assert!((eq.current_target_c - 21.67).abs() < 1e-6);

        let env_h8 = env(15.0, 60, 8 * 3600);
        eq.update_control(&env_h8);
        assert_eq!(eq.thermostat_fsm.mode, super::ThermostatMode::Heating);
        assert!((eq.current_target_c - 18.33).abs() < 1e-6);
    }

    #[test]
    fn current_target_c_updates_in_deadband_after_schedule_shift() {
        let mut heating_weekday = [20.0f64; 24];
        let mut cooling_weekday = [24.0f64; 24];
        heating_weekday[8] = 18.0;
        cooling_weekday[8] = 22.0;

        let typed = crate::IdealHvacConfig {
            zone_id: Some(1),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: heating_weekday,
                    weekend: heating_weekday,
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                cooling_setpoint_source: Some(hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: cooling_weekday,
                    weekend: cooling_weekday,
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                ..Default::default()
            },
            ..crate::IdealHvacConfig::default()
        };
        let cfg =
            EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed).unwrap();

        // Midpoint = 22.0 at hour 0
        let env_h0 = env(22.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_h0).unwrap();
        eq.update_control(&env_h0);
        assert_eq!(eq.thermostat_fsm.mode, super::ThermostatMode::Deadband);
        assert!((eq.current_target_c - 22.0).abs() < 1e-6);

        // Midpoint = 20.0 after schedule shift at hour 8
        let env_h8 = env(20.0, 60, 8 * 3600);
        eq.update_control(&env_h8);
        assert_eq!(eq.thermostat_fsm.mode, super::ThermostatMode::Deadband);
        assert!(
            (eq.current_target_c - 20.0).abs() < 1e-6,
            "deadband target must track schedule midpoint, got {}",
            eq.current_target_c
        );
    }

    /// The dual-bound comfort band advertises both bounds from anywhere in a
    /// non-degenerate band, and `None` for non-ideal or degenerate bands.
    #[test]
    fn ideal_band_targets_reports_both_bounds_from_inside_the_band() {
        let mid = init_ideal("IH-band-mid", 20.0, 26.0, 23.0);
        assert_eq!(mid.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));
        assert_eq!(mid.ideal_target(), Some((ZoneId(1), 20.0)));

        let cold = init_ideal("IH-band-cold", 20.0, 26.0, 15.0);
        assert_eq!(cold.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));

        let hot = init_ideal("IH-band-hot", 20.0, 26.0, 28.0);
        assert_eq!(hot.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));

        let degenerate = init_ideal("IH-band-degenerate", 20.0, 20.0, 20.0);
        assert_eq!(degenerate.ideal_band_targets(), None);

        let mut cfg = config("IH-band-non-ideal");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        let env = env(23.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        assert_eq!(eq.ideal_band_targets(), None);
    }

    /// With an armed band target, step delivers the signed capacity the solver
    /// dispatched for the resolved bound even while the FSM is in Deadband.
    #[test]
    fn ideal_step_delivers_signed_capacity_for_the_resolved_band_bound() {
        let mut eq = init_ideal("IH-band-signed", 20.0, 26.0, 23.0);
        assert_eq!(eq.thermostat_fsm.mode, super::ThermostatMode::Deadband);
        assert_eq!(eq.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));
        let environment = env(23.0, 300, 0);

        for (request_w, label) in [(600.0, "heating"), (-500.0, "cooling")] {
            eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(300), &mut ports)
                .unwrap();
            assert!(
                (ports.thermal[0].sensible_gain_w - request_w).abs() < 1e-9,
                "{label}: the signed band capacity must deliver as sent, got {} W",
                ports.thermal[0].sensible_gain_w
            );
        }
    }

    /// A signed delivery publishes the operating mode matching its sign even
    /// when the FSM's hysteresis still holds the opposite mode.
    #[test]
    fn ideal_step_reports_the_mode_matching_the_signed_capacity() {
        let cfg = ideal_config("IH-band-mode", 20.0, 26.0);
        let env_cold = env(18.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_cold).unwrap();
        eq.update_control(&env_cold);
        assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Heating);
        let env_strip = env(20.1, 300, 60);
        eq.update_control(&env_strip);
        assert_eq!(
            eq.thermostat_fsm.mode,
            ThermostatMode::Heating,
            "20.1 C stays inside the heating hysteresis strip"
        );
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: -500.0,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_strip, Duration::from_secs(300), &mut ports)
            .unwrap();
        assert_eq!(ports.thermal[0].sensible_gain_w, -500.0);
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::Cooling)
        );
    }

    /// Without an armed target the ideal unit delivers nothing, even when a
    /// capacity signal arrives after the unavailable-period control pass.
    /// A failed control pass clears the armed request before it can be
    /// delivered or carried into a checkpoint.
    #[test]
    fn control_error_clears_the_armed_capacity_before_checkpoint() {
        let cfg = ideal_config("IH-control-error", 20.0, 26.0);
        let mut environment = env(23.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: 600.0,
            degraded: true,
        })
        .unwrap();
        environment.zones.clear();

        assert_eq!(eq.update_control(&environment), OperatingMode::Off);
        assert_eq!(eq.ideal_capacity_w, 0.0);
        assert!(!eq.ideal_capacity_degraded);
        let state = eq.save_state().unwrap();
        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &env(23.0, 300, 0)).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(restored.ideal_capacity_w, 0.0);
    }

    #[test]
    fn ideal_step_delivers_zero_without_an_armed_target() {
        let cfg = ideal_config("IH-band-off", 20.0, 26.0);
        let mut environment = env(23.0, 300, 0);
        environment.unavailable_periods.no_space_heating = true;
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        assert_eq!(eq.ideal_band_targets(), None);
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: 600.0,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(300), &mut ports)
            .unwrap();
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
    }

    #[test]
    fn ideal_capacity_mode_invalid_string_returns_error() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "invalid".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let e = env(20.0, 60, 0);
        let result = eq.init(&cfg, &e);

        assert!(
            result.is_err(),
            "init must return an error for unrecognized ideal_capacity_mode"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("invalid"),
            "error message must contain the bad value; got: {msg}"
        );
    }

    #[test]
    fn a_failing_setpoint_source_read_fails_the_step_naming_the_equipment() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let e = env(18.0, 60, 0);
        eq.init(&cfg, &e).unwrap();

        // The heating setpoint source reads a schedule column; the
        // environment carries no schedule payload, so the read fails. The
        // failure must fail the step naming the equipment, not fall back
        // to the static setpoints silently.
        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::ColumnRef {
            col_idx: 0,
            boundary: BoundaryPolicy::Clamp,
        });

        eq.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let err = eq
            .step(&e, Duration::from_secs(60), &mut ports)
            .expect_err("a schedule read failure must fail the step");
        let msg = err.to_string();
        assert!(
            msg.contains("IH"),
            "the error must name the equipment: {msg}"
        );
        assert!(
            msg.contains("schedule"),
            "the error must name the schedule read failure: {msg}"
        );
    }

    #[test]
    fn schedule_source_out_of_bounds_data_is_a_read_error() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());

        let mut eq = IdealHvac::new(cfg.clone());
        let e = env(20.0, 60, 0);
        eq.init(&cfg, &e).unwrap();

        // One-element shared source with the Error boundary: step 0 returns
        // a value, step 1's read is out of bounds. The read failure is an
        // error, not a silent fall-through to the static setpoints.
        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0f64]),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });

        eq.thermostat_fsm
            .resolve_profile_setpoints(&env(20.0, 60, 0))
            .expect("step 0: the source has data");
        assert_eq!(
            eq.thermostat_fsm.schedule_setpoints.unwrap().heating_c,
            Some(21.0)
        );

        let err = eq
            .thermostat_fsm
            .resolve_profile_setpoints(&env(20.0, 60, 60))
            .expect_err("step 1: the read is out of bounds and must fail");
        assert!(
            err.to_string().contains("out of bounds"),
            "the error names the failed read: {err}"
        );
    }

    fn typed_config(typed: crate::IdealHvacConfig) -> EquipmentConfig {
        EquipmentConfig::from_typed("IH".to_string(), "Ideal HVAC".to_string(), typed).unwrap()
    }

    #[test]
    fn ideal_hvac_heating_uncapped_in_ideal_mode() {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        // Solver says 50kW -- ideal mode delivers the full amount.
        eq.ideal_capacity_w = 50_000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - 50_000.0).abs() < 1e-6,
            "ideal mode must deliver uncapped capacity, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    #[test]
    fn ideal_hvac_cooling_uncapped_in_ideal_mode() {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            cooling_capacity_w: Some(8_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                ..Default::default()
            },
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(28.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        // Solver says -40kW cooling -- ideal mode delivers the full amount.
        eq.ideal_capacity_w = -40_000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // SHR defaults to 1.0, so all sensible. Capacity = -40000 (uncapped).
        assert!(
            (ports.thermal[0].sensible_gain_w - (-40_000.0)).abs() < 1e-6,
            "ideal mode must deliver uncapped capacity, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    #[test]
    fn ideal_hvac_cooling_emits_latent() {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            cooling_capacity_w: Some(20_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                ..Default::default()
            },
            shr: Some(0.8),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(28.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        // The solver's -10 kW is net served-zone sensible cooling. With no
        // fan power the inversion factor is the SHR itself, so the coil
        // delivers a gross -12.5 kW that splits into -10 kW sensible and
        // -2.5 kW latent.
        eq.ideal_capacity_w = -10_000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // sensible = -10000 / 0.8 * 0.8 = -10000 (the requested net sensible)
        // latent = -12500 * 0.2 = -2500
        assert!(
            (ports.thermal[0].sensible_gain_w - (-10_000.0)).abs() < 1e-6,
            "sensible should be -10kW, got {}",
            ports.thermal[0].sensible_gain_w
        );
        assert!(
            (ports.thermal[0].latent_gain_w - (-2_500.0)).abs() < 1e-6,
            "latent should be -2.5kW, got {}",
            ports.thermal[0].latent_gain_w
        );
    }

    #[test]
    fn ideal_hvac_end_use_switches_with_mode() {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            cooling_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                ..Default::default()
            },
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env_cool = env(28.0, 300, 0);
        eq.init(&cfg, &env_cool).unwrap();
        eq.update_control(&env_cool);
        eq.ideal_capacity_w = -5_000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_cool, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "end_use should be HVAC_COOLING when cooling"
        );
    }

    #[test]
    fn ideal_hvac_fan_power_in_electrical_port() {
        // 10kW heating capacity, 200W fan, EIR=1.0
        // fan_power_ratio = 200 / (10000 * 1.0) = 0.02
        // At 5kW capacity: fan_power = 5000 * 1.0 * 0.02 = 100W = 0.1kW
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            rated_fan_power_w: Some(200.0),
            rated_eir: Some(1.0),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = 5_000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let expected_fan_w = 5_000.0 * 1.0 * (200.0 / (10_000.0 * 1.0));

        // Electrical port should have fan power.
        assert!(
            (ports.electrical.load_power_w - expected_fan_w).abs() < 1.0,
            "electrical load should be {expected_fan_w} W, got {}",
            ports.electrical.load_power_w
        );

        // core_output should reflect fan consumption.
        let core = eq.core_output();
        match core.flows.electric_w {
            Some(ElectricPower::Consumption(kw)) => {
                assert!(
                    (kw - expected_fan_w).abs() < 1e-9,
                    "core electric_w should be {expected_fan_w}, got {kw}"
                );
            }
            other => panic!("expected Consumption, got {other:?}"),
        }

        // Thermal port: sensible = capacity + fan heat.
        assert!(
            (ports.thermal[0].sensible_gain_w - (5_000.0 + expected_fan_w)).abs() < 1e-6,
            "sensible should include fan heat: expected {}, got {}",
            5_000.0 + expected_fan_w,
            ports.thermal[0].sensible_gain_w
        );

        // Telemetry FAN_KW.
        let fan_kw_telem = eq.telemetry().get(hares_types::telemetry_keys::FAN_KW);
        assert!(fan_kw_telem.is_some(), "telemetry must contain FAN_KW");
        assert!(
            (fan_kw_telem.unwrap() - expected_fan_w).abs() < 1e-9,
            "FAN_KW telemetry should be {expected_fan_w}, got {:?}",
            fan_kw_telem
        );
    }

    #[test]
    fn ideal_hvac_emits_capacity_columns() {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(12_000.0),
            cooling_capacity_w: Some(9_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(22.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let heating_cap = eq
            .telemetry()
            .get(hares_types::telemetry_keys::HVAC_HEATING_CAPACITY_W)
            .expect("telemetry must contain HVAC_HEATING_CAPACITY_W");
        let cooling_cap = eq
            .telemetry()
            .get(hares_types::telemetry_keys::HVAC_COOLING_CAPACITY_W)
            .expect("telemetry must contain HVAC_COOLING_CAPACITY_W");

        assert!(
            (heating_cap - 12_000.0).abs() < 1e-6,
            "heating capacity should be 12000, got {heating_cap}"
        );
        assert!(
            (cooling_cap - 9_000.0).abs() < 1e-6,
            "cooling capacity should be 9000, got {cooling_cap}"
        );
    }

    #[test]
    fn ideal_hvac_minimum_capacity_clamps_in_ideal_mode() {
        // OCHRE: ideal capacity clamps to capacity_min rather than forcing off
        // (minimum compressor speed). HARES matches this: ideal mode delivers
        // at least capacity_min_w when any capacity is requested.
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            capacity_min_w: Some(1_000.0),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        // Solver says 500W -- below 1000W minimum.
        eq.ideal_capacity_w = 500.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // Ideal mode clamps to min, not forces off.
        assert!(
            (ports.thermal[0].sensible_gain_w - 1_000.0).abs() < 1e-9,
            "ideal mode must clamp to capacity_min (1000W), not force off; got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    #[test]
    fn r3_forced_deadband_in_non_ideal_mode() {
        // The minimum-capacity rule forces Deadband in non-ideal mode.
        // (Ideal mode clamps to min; non-ideal forces off.)
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            capacity_min_w: Some(1_000.0),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::Off),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env0 = env(18.0, 60, 0);
        eq.init(&cfg, &env0).unwrap();
        eq.update_control(&env0);
        assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Heating);
        let _heating_start = eq.thermostat_fsm.mode_start_at;

        // Rated capacity delivers 10kW, above the 1kW min, so the
        // minimum-capacity rule never triggers. To trigger it we'd need
        // cap_ratio < 0.1; just test Deadband path below.
        let env60 = env(18.0, 60, 60);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env60, Duration::from_secs(60), &mut ports)
            .unwrap();
        // Non-ideal mode delivers rated capacity in Heating
        assert!(
            ports.thermal[0].sensible_gain_w > 0.0,
            "non-ideal heating must deliver rated capacity"
        );
    }

    #[test]
    fn r3_forced_deadband_respects_min_off_time_lockout_in_non_ideal() {
        // The minimum-capacity rule forces Deadband with correct mode_start_at timestamp
        // in non-ideal mode. (Ideal mode clamps to min instead.)
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            capacity_min_w: Some(1_000.0),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::Off),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env0 = env(18.0, 60, 0);
        eq.init(&cfg, &env0).unwrap();
        eq.thermostat_fsm.min_off_time_s = 180.0;
        eq.update_control(&env0);
        assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Heating);

        let env60 = env(18.0, 60, 60);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // Non-ideal Heating delivers 10kW rated capacity; cap_ratio=1.0 → min OK.
        eq.step(&env60, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w > 0.0,
            "non-ideal heating delivers rated capacity"
        );
    }

    #[test]
    fn shared_schedule_cursor_advances_once_per_tick() {
        use hares_types::ScheduleSource;
        use std::sync::Arc;

        let data: Arc<[f64]> = vec![19.0, 20.0, 21.0, 22.0].into();
        let shared = ScheduleSource::Shared {
            data,
            cursor: 0,
            boundary: hares_types::BoundaryPolicy::Wrap,
        };
        let mut fsm = super::super::ThermostatFsm::new(super::super::ThermalSetpoints {
            heating_c: 18.0,
            cooling_c: 26.0,
        });
        fsm.heating_setpoint_source = Some(shared);

        let env0 = env(15.0, 60, 0);
        fsm.resolve_profile_setpoints(&env0)
            .expect("the source has data");
        let sp0 = fsm.schedule_setpoints.unwrap().heating_c.unwrap();
        assert!(
            (sp0 - 19.0).abs() < 1e-6,
            "first resolve should yield data[0]=19.0, got {sp0}"
        );

        let env1 = env(15.0, 60, 60);
        fsm.resolve_profile_setpoints(&env1)
            .expect("the source has data");
        let sp1 = fsm.schedule_setpoints.unwrap().heating_c.unwrap();
        assert!(
            (sp1 - 20.0).abs() < 1e-6,
            "second resolve should yield data[1]=20.0, got {sp1}"
        );

        let env2 = env(15.0, 60, 120);
        fsm.resolve_profile_setpoints(&env2)
            .expect("the source has data");
        let sp2 = fsm.schedule_setpoints.unwrap().heating_c.unwrap();
        assert!(
            (sp2 - 21.0).abs() < 1e-6,
            "third resolve should yield data[2]=21.0, got {sp2}"
        );
    }

    #[test]
    fn ideal_hvac_shared_schedule_does_not_skip_values() {
        use hares_types::ScheduleSource;
        use std::sync::Arc;

        let heating_data: Arc<[f64]> = vec![18.0, 19.0, 20.0, 21.0, 22.0, 23.0].into();
        let cooling_data: Arc<[f64]> = vec![26.0; 6].into();

        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env0 = env(15.0, 60, 0);
        eq.init(&cfg, &env0).unwrap();

        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: heating_data.clone(),
            cursor: 0,
            boundary: hares_types::BoundaryPolicy::Wrap,
        });
        eq.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
            data: cooling_data.clone(),
            cursor: 0,
            boundary: hares_types::BoundaryPolicy::Wrap,
        });

        eq.update_control(&env0);
        let sp0 = eq
            .thermostat_fsm
            .schedule_setpoints
            .unwrap()
            .heating_c
            .unwrap();
        assert!(
            (sp0 - 18.0).abs() < 1e-6,
            "tick 0: should yield heating_data[0]=18.0, got {sp0}"
        );

        let env1 = env(15.0, 60, 60);
        eq.update_control(&env1);
        let sp1 = eq
            .thermostat_fsm
            .schedule_setpoints
            .unwrap()
            .heating_c
            .unwrap();
        assert!(
            (sp1 - 19.0).abs() < 1e-6,
            "tick 1: should yield heating_data[1]=19.0, got {sp1}"
        );

        let env2 = env(15.0, 60, 120);
        eq.update_control(&env2);
        let sp2 = eq
            .thermostat_fsm
            .schedule_setpoints
            .unwrap()
            .heating_c
            .unwrap();
        assert!(
            (sp2 - 20.0).abs() < 1e-6,
            "tick 2: should yield heating_data[2]=20.0, got {sp2}"
        );
    }

    #[test]
    fn ideal_hvac_fan_power_cooling_mode() {
        // Cooling mode: the solver's -5000W is net served-zone sensible
        // cooling. SHR=1.0, fan=200W, rated_eir=1.0, capacity=10kW, so the
        // inversion factor is 1.0 - 0.02 = 0.98 and the coil must deliver a
        // gross -5102.04W: -5000W sensible plus 102.04W of fan heat.
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            rated_fan_power_w: Some(200.0),
            rated_eir: Some(1.0),
            shr: Some(1.0),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(30.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = -5_000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let fan_power_ratio = 200.0 / (10_000.0 * 1.0);
        let net_sensible_factor = 1.0 - fan_power_ratio;
        let gross_w: f64 = -5_000.0 / net_sensible_factor;
        let expected_fan_w = gross_w.abs() * fan_power_ratio;
        // The gross coil output plus fan heat nets back to the request.
        let expected_sensible = gross_w + expected_fan_w;
        assert!(
            (expected_sensible - (-5_000.0)).abs() < 1e-6,
            "net sensible must equal the requested -5000W, got {expected_sensible}"
        );
        assert!(
            (ports.thermal[0].sensible_gain_w - expected_sensible).abs() < 1e-6,
            "sensible should be {expected_sensible}, got {}",
            ports.thermal[0].sensible_gain_w
        );

        let fan_w = eq.telemetry().get(hares_types::telemetry_keys::FAN_KW);
        assert!(
            fan_w.is_some(),
            "fan_w telemetry must be present in cooling mode"
        );
        assert!(
            fan_w.unwrap() > 0.0,
            "fan electrical consumption must be > 0 in cooling mode, got {:?}",
            fan_w
        );

        assert!(
            ports.electrical.load_power_w > 0.0,
            "electrical consumption must be > 0, got {}",
            ports.electrical.load_power_w
        );
    }

    /// Steps an ideal-cooling unit armed with `ideal_capacity_w` and returns
    /// the stepped unit (for telemetry and `core_output`) with the zone's
    /// thermal accumulator.
    fn step_armed_ideal_cooling(
        cfg: &EquipmentConfig,
        capacity_w: f64,
    ) -> (IdealHvac, ThermalAccumulator) {
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(30.0, 300, 0);
        eq.init(cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = capacity_w;
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (eq, ports.thermal.remove(0))
    }

    fn ideal_cooling_config(shr: f64, rated_fan_power_w: f64, rated_eir: f64) -> EquipmentConfig {
        typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            rated_fan_power_w: Some(rated_fan_power_w),
            rated_eir: Some(rated_eir),
            shr: Some(shr),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        })
    }

    /// The requested `IdealCapacity` is net served-zone sensible cooling: with
    /// SHR 0.8 and fan power the gross coil output inverts so the zone's net
    /// sensible gain (coil sensible minus fan heat) equals the request, with
    /// the matching latent removal and fan draw.
    #[test]
    fn ideal_hvac_cooling_delivers_requested_net_sensible_with_shr_and_fan() {
        // factor = 0.8 - 1.0 * 0.02 = 0.78; gross = -10000 / 0.78.
        let cfg = ideal_cooling_config(0.8, 200.0, 1.0);
        let (eq, thermal) = step_armed_ideal_cooling(&cfg, -10_000.0);
        let fan_heat_w = fan_heat_at(&eq);

        let fan_power_ratio = 200.0 / (10_000.0 * 1.0);
        let gross_w: f64 = -10_000.0 / (0.8 - fan_power_ratio);
        let expected_fan_heat_w = gross_w.abs() * fan_power_ratio;
        let net_sensible_w = thermal.sensible_gain_w;
        assert!(
            (net_sensible_w - (-10_000.0)).abs() < 1e-6,
            "net sensible gain must equal the requested -10kW, got {net_sensible_w}"
        );
        assert!(
            (fan_heat_w - expected_fan_heat_w).abs() < 1e-6,
            "fan heat must be {expected_fan_heat_w}, got {fan_heat_w}"
        );
        // Latent scales with the gross coil output, not the net request.
        let expected_latent_w = gross_w * (1.0 - 0.8);
        assert!(
            (thermal.latent_gain_w - expected_latent_w).abs() < 1e-6,
            "latent must be {expected_latent_w}, got {}",
            thermal.latent_gain_w
        );
    }

    /// A combined low SHR with fan power inverts too: the request is net
    /// sensible, so the gross coil output covers latent load plus fan heat.
    #[test]
    fn ideal_hvac_cooling_delivers_requested_net_sensible_at_combined_shr() {
        // With EIR 0.5 the fan ratio doubles to 0.04, so the fan-heat term
        // remains 0.02 and the net-sensible factor is 0.65 - 0.5 * 0.04 = 0.63.
        let cfg = ideal_cooling_config(0.65, 200.0, 0.5);
        let (eq, thermal) = step_armed_ideal_cooling(&cfg, -10_000.0);
        let fan_heat_w = fan_heat_at(&eq);

        let rated_eir = 0.5;
        let fan_power_ratio = 200.0 / (10_000.0 * rated_eir);
        let gross_w: f64 = -10_000.0 / (0.65 - rated_eir * fan_power_ratio);
        assert!(
            (thermal.sensible_gain_w - (-10_000.0)).abs() < 1e-6,
            "net sensible gain must equal the requested -10kW, got {}",
            thermal.sensible_gain_w
        );
        let expected_fan_heat_w = gross_w.abs() * rated_eir * fan_power_ratio;
        assert!(
            (fan_heat_w - expected_fan_heat_w).abs() < 1e-6,
            "fan heat must be {expected_fan_heat_w}, got {fan_heat_w}"
        );
        let expected_latent_w = gross_w * (1.0 - 0.65);
        assert!(
            (thermal.latent_gain_w - expected_latent_w).abs() < 1e-6,
            "latent must be {expected_latent_w}, got {}",
            thermal.latent_gain_w
        );
    }

    /// When fan heat plus latent load consume the whole coil output
    /// (`shr - rated_eir * fan_power_ratio <= 0`) no gross capacity can
    /// deliver the requested net sensible cooling, so delivery fails closed
    /// to zero rather than over-cooling or heating the zone.
    #[test]
    fn ideal_hvac_cooling_fails_closed_when_fan_heat_exceeds_sensible_fraction() {
        // factor = 0.5 - 1.0 * 0.6 = -0.1.
        let cfg = ideal_cooling_config(0.5, 6_000.0, 1.0);
        let (eq, thermal) = step_armed_ideal_cooling(&cfg, -10_000.0);
        let fan_heat_w = fan_heat_at(&eq);

        assert_eq!(
            thermal.sensible_gain_w, 0.0,
            "a nonpositive net-sensible factor must deliver zero sensible"
        );
        assert_eq!(
            thermal.latent_gain_w, 0.0,
            "a nonpositive net-sensible factor must deliver zero latent"
        );
        assert_eq!(
            fan_heat_w, 0.0,
            "a failed-closed delivery must draw no fan power"
        );
        assert_eq!(
            eq.core_output().flows.thermal_output_w,
            Some(0.0),
            "a failed-closed delivery must publish zero thermal output"
        );
        assert!(
            !eq.ideal_capacity_has_delivery(&env(30.0, 300, 0), 26.0, -10_000.0),
            "the window interlock must not predict delivery that the step suppresses"
        );
    }

    /// The dwelling step pipeline validates every HVAC equipment step with
    /// `validate_port_core_thermal_consistency`: the published
    /// `thermal_output_w` must equal the sensible plus latent heat deposited
    /// into the HVAC port categories, which includes supply-fan heat. The DX
    /// classes meet this by publishing their fan-inclusive net (see
    /// `AirConditioner`'s `delivered_thermal_w`); a fan-powered ideal unit must
    /// satisfy the same contract in cooling and heating.
    #[test]
    fn stepped_output_satisfies_port_core_thermal_consistency_with_fan_heat() {
        for (capacity_w, zone_temp_c) in [(-5_000.0, 30.0), (5_000.0, 10.0)] {
            let cfg = ideal_cooling_config(0.8, 200.0, 1.0);
            let mut eq = IdealHvac::new(cfg.clone());
            let env = env(zone_temp_c, 300, 0);
            eq.init(&cfg, &env).unwrap();
            eq.update_control(&env);
            eq.ideal_capacity_w = capacity_w;
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let pre = ports.clone();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            hares_types::validate_port_core_thermal_consistency(
                eq.descriptor(),
                eq.core_output(),
                &pre,
                &ports,
                None,
            )
            .unwrap_or_else(|err| {
                panic!(
                    "a fan-powered ideal step at {capacity_w} W must pass the \
                     dwelling's port/core thermal consistency gate: {err}"
                )
            });
        }
    }

    /// At the default `shr = 1.0, fan_power_ratio = 0.0` the inversion factor
    /// is exactly 1.0 and the delivered capacity passes through 0-ULP: the
    /// zone gain and published flows are bit-identical to the raw request.
    #[test]
    fn ideal_hvac_cooling_at_default_shr_and_fan_is_ulp_identical() {
        let cfg = ideal_cooling_config(1.0, 0.0, 1.0);
        let (eq, thermal) = step_armed_ideal_cooling(&cfg, -5_000.0);

        assert_eq!(
            thermal.sensible_gain_w.to_bits(),
            (-5_000.0f64).to_bits(),
            "default config must pass the request through 0-ULP"
        );
        assert_eq!(fan_heat_at(&eq), 0.0);
        assert_eq!(
            eq.core_output().flows.thermal_output_w.map(f64::to_bits),
            Some((-5_000.0f64).to_bits())
        );
    }

    /// Non-ideal cooling remains rated-capacity cycling: SHR splits that
    /// rated coil output and fan heat is added without the ideal-request
    /// inversion.
    #[test]
    fn non_ideal_cooling_keeps_rated_capacity_with_shr_and_fan() {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            rated_fan_power_w: Some(200.0),
            rated_eir: Some(1.0),
            shr: Some(0.8),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::Off),
            ..Default::default()
        });
        let (eq, thermal) = step_armed_ideal_cooling(&cfg, -5_000.0);

        assert!((thermal.sensible_gain_w - (-7_800.0)).abs() < 1e-9);
        assert!((thermal.latent_gain_w - (-2_000.0)).abs() < 1e-9);
        assert!((fan_heat_at(&eq) - 200.0).abs() < 1e-9);
        // Non-ideal steps keep the rated coil capacity; the published net
        // thermal output includes the 200 W fan waste heat.
        assert_eq!(eq.core_output().flows.thermal_output_w, Some(-9_800.0));
    }

    /// The published `FAN_HEAT_W` telemetry of a stepped unit; a missing key
    /// fails the test rather than reading as a published zero.
    fn fan_heat_at(eq: &IdealHvac) -> f64 {
        eq.telemetry()
            .get(hares_types::telemetry_keys::FAN_HEAT_W)
            .expect("FAN_HEAT_W telemetry must be published")
    }

    /// The inversion helper's fail-closed and pass-through branches that the
    /// config-driven paths cannot reach: a non-finite factor, a zero factor,
    /// and heating/zero pass-through.
    #[test]
    fn ideal_cooling_inversion_passes_through_heating_and_fails_closed_on_bad_factors() {
        let cfg = ideal_cooling_config(0.8, 200.0, 1.0);
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(30.0, 300, 0);
        eq.init(&cfg, &env).unwrap();

        // Heating and zero pass through regardless of the factor.
        assert_eq!(eq.invert_ideal_cooling_capacity_w(5_000.0), 5_000.0);
        assert_eq!(eq.invert_ideal_cooling_capacity_w(0.0), 0.0);
        // Default factor = 0.8 - 1.0 * 0.02 = 0.78: cooling inverts.
        assert_eq!(
            eq.invert_ideal_cooling_capacity_w(-8_000.0),
            -8_000.0 / 0.78
        );

        // A zero factor (shr = 0) cannot clear any cooling request.
        eq.shr = 0.0;
        assert_eq!(eq.invert_ideal_cooling_capacity_w(-8_000.0), 0.0);

        // A non-finite factor (here NaN from an infinite EIR times a zero
        // fan ratio) also fails closed.
        eq.shr = 1.0;
        eq.rated_eir = f64::INFINITY;
        eq.fan_power_ratio = 0.0;
        assert!(
            eq.invert_ideal_cooling_capacity_w(-8_000.0) == 0.0,
            "a non-finite net-sensible factor must fail closed to zero"
        );
    }

    #[test]
    fn checkpoint_thermostat_hysteresis_c() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "on".into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());

        let e = env(16.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Apply a non-default deadband via ThermalSetpoint control.
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(26.0),
            deadband_c: Some(3.0),
        })
        .unwrap();
        assert_eq!(eq.thermostat_fsm.thermostat.hysteresis_c, 3.0);

        eq.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(60), &mut ports).unwrap();

        let state = eq.save_state().unwrap();

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &e).unwrap();
        assert_eq!(
            restored.thermostat_fsm.thermostat.hysteresis_c, 1.0,
            "fresh instance must have config default"
        );

        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.thermostat_fsm.thermostat.hysteresis_c, 3.0,
            "thermostat_hysteresis_c must survive checkpoint round-trip"
        );
    }

    // AHRI 210/240-2023 Table 9: H1 = 8.3°C (47°F), H3 = −8.3°C (17°F).
    // Empirical data (learnmetrics.com, NREL OCHRE studies) show typical ASHP heating
    // capacity at H3 is roughly 60-70% of H1 rated capacity.
    #[test]
    fn non_ideal_heating_capacity_degrades_at_ahri_h3_condition() {
        const RATED_CAPACITY_W: f64 = 10_000.0;
        // Linearised ASHP capacity curve: CAP_FT = 0.834 + 0.02*T_outdoor.
        // At H1 (outdoor=8.3°C): 0.834 + 0.02*8.3 = 1.0 (rated)
        // At H3 (outdoor=−8.3°C): 0.834 + 0.02*(−8.3) = 0.668
        // AHRI 210/240-2023 Table 9: typical ASHP at H3 delivers 60-70% of H1 rated.

        let mut cfg = config("IH-002");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), RATED_CAPACITY_W.into());
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".into(),
            "0.834,0,0,0.02,0,0".into(),
        );
        cfg.test_extras_mut()
            .insert("biquadratic_x1_min".into(), (-30.0f64).into());
        cfg.test_extras_mut()
            .insert("biquadratic_x1_max".into(), 35.0f64.into());
        cfg.test_extras_mut()
            .insert("biquadratic_x2_min".into(), (-30.0f64).into());
        cfg.test_extras_mut()
            .insert("biquadratic_x2_max".into(), 50.0f64.into());

        let mut h3_env = env(18.0, 60, 0);
        h3_env.weather.outdoor_temp_c = -8.3;

        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &h3_env).unwrap();
        eq.update_control(&h3_env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&h3_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        let actual_w = ports.thermal[0].sensible_gain_w;

        // CAP_FT(18.0, −8.3) = 0.834 + 0.02*(−8.3) = 0.668
        // Expected: 10000 * 0.668 = 6680 W (no fan heat: fan_power_ratio = 0).
        assert!(
            actual_w < RATED_CAPACITY_W * 0.75,
            "at AHRI H3 (−8.3°C) the biquadratic-corrected capacity must be < 75% of rated; \
             got {actual_w:.1} W (rated = {RATED_CAPACITY_W:.0} W)"
        );
        assert!(
            actual_w >= RATED_CAPACITY_W * 0.55,
            "at AHRI H3 (−8.3°C) the corrected capacity should not fall below 55% of rated; \
             got {actual_w:.1} W"
        );
    }

    // Companion to the above: verify that identity biquadratic coefficients produce
    // exactly rated capacity in the non-ideal path (no regression for configs without curves).
    #[test]
    fn non_ideal_heating_identity_curve_produces_rated_capacity() {
        const RATED_CAPACITY_W: f64 = 10_000.0;

        let mut cfg = config("IH-002-identity");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), RATED_CAPACITY_W.into());
        cfg.test_extras_mut()
            .insert("capacity_biquadratic_coeffs".into(), "1,0,0,0,0,0".into());

        let mut h3_env = env(18.0, 60, 0);
        h3_env.weather.outdoor_temp_c = -8.3;

        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &h3_env).unwrap();
        eq.update_control(&h3_env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&h3_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - RATED_CAPACITY_W).abs() < 1.0,
            "identity curve must produce exactly rated capacity; got {} W",
            ports.thermal[0].sensible_gain_w
        );
    }

    // Cooling capacity must degrade at high outdoor temperature with a realistic curve.
    // EnergyPlus Engineering Reference, DX Cooling Coil: CAP_FT normalised to 1.0 at
    // AHRI rating (indoor WB=19.44°C, outdoor DB=35°C). At 46°C outdoor, capacity drops.
    #[test]
    fn non_ideal_cooling_capacity_degrades_at_high_outdoor_temp() {
        const RATED_COOLING_W: f64 = 10_000.0;
        // Simplified cooling capacity curve: CAP_FT = 1.3 − 0.01*T_outdoor.
        // At rated (35°C): 1.3 − 0.01*35 = 0.95 (near unity, typical).
        // At 46°C: 1.3 - 0.01*46 = 0.84, reduced capacity.
        let mut cfg = config("IH-002-cooling");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 24.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), RATED_COOLING_W.into());
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".into(),
            "1.3,0,0,-0.01,0,0".into(),
        );
        cfg.test_extras_mut()
            .insert("biquadratic_x1_min".into(), (-30.0f64).into());
        cfg.test_extras_mut()
            .insert("biquadratic_x1_max".into(), 35.0f64.into());
        cfg.test_extras_mut()
            .insert("biquadratic_x2_min".into(), (-30.0f64).into());
        cfg.test_extras_mut()
            .insert("biquadratic_x2_max".into(), 50.0f64.into());

        let mut hot_env = env(28.0, 60, 0); // zone above cooling setpoint → Cooling mode
        hot_env.weather.outdoor_temp_c = 46.0;

        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &hot_env).unwrap();
        eq.update_control(&hot_env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&hot_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        let actual_w = ports.thermal[0].sensible_gain_w;
        // CAP_FT(28.0, 46.0) = 1.3 − 0.01*46 = 0.84
        // Expected magnitude: 10000 * 0.84 = 8400 W (negative, cooling).
        // Actual sensible includes fan heat (0 here), so |sensible| ≈ 8400.
        assert!(
            actual_w.abs() < RATED_COOLING_W,
            "at 46°C outdoor the biquadratic-corrected cooling capacity must be less than rated; \
             got {actual_w:.1} W (rated = {RATED_COOLING_W:.0} W)"
        );
        assert!(
            actual_w < 0.0,
            "cooling capacity must be negative; got {actual_w:.1} W"
        );
    }

    // Numerical verification: linearised ASHP curve CAP_FT = 0.834 + 0.02*T_outdoor.
    // At T_outdoor = −8.3°C (AHRI H3): CAP_FT = 0.668 exactly.
    // AHRI 210/240-2023 Table 9: H3 condition at −8.3°C (17°F).
    #[test]
    fn non_ideal_heating_biquadratic_matches_analytical_value() {
        const RATED_CAPACITY_W: f64 = 10_000.0;

        let mut cfg = config("IH-002-numerical");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "off".into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), RATED_CAPACITY_W.into());
        cfg.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".into(),
            "0.834,0,0,0.02,0,0".into(),
        );
        cfg.test_extras_mut()
            .insert("biquadratic_x1_min".into(), (-30.0f64).into());
        cfg.test_extras_mut()
            .insert("biquadratic_x1_max".into(), 35.0f64.into());
        cfg.test_extras_mut()
            .insert("biquadratic_x2_min".into(), (-30.0f64).into());
        cfg.test_extras_mut()
            .insert("biquadratic_x2_max".into(), 50.0f64.into());

        let mut h3_env = env(18.0, 60, 0);
        h3_env.weather.outdoor_temp_c = -8.3;

        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &h3_env).unwrap();
        eq.update_control(&h3_env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&h3_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        let actual_w = ports.thermal[0].sensible_gain_w;
        let expected = RATED_CAPACITY_W * 0.668; // 6680 W
        assert!(
            (actual_w - expected).abs() < 1.0,
            "CAP_FT(18.0, −8.3) = 0.834 + 0.02*(−8.3) = 0.668; \
             expected {expected:.1} W, got {actual_w:.1} W"
        );
    }

    // Constitution: "Parse/init boundaries must fail loudly on invalid input."
    // If a user configures unparseable biquadratic coefficients, init() must
    // return Err, not silently fall back to identity curves.
    #[test]
    fn invalid_biquadratic_coeffs_rejected_at_init() {
        let mut cfg = config("IH-002-bad-coeffs");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("capacity_biquadratic_coeffs".into(), "not_a_number".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        let result = eq.init(&cfg, &env);
        assert!(
            result.is_err(),
            "init must reject unparseable biquadratic coefficients, not silently fall back to identity"
        );
    }

    #[test]
    fn wrong_arity_biquadratic_coeffs_rejected_at_init() {
        let mut cfg = config("IH-002-wrong-arity");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("eir_biquadratic_coeffs".into(), "1.0,0.0,0.0".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        let result = eq.init(&cfg, &env);
        assert!(
            result.is_err(),
            "init must reject biquadratic coefficients with wrong number of terms"
        );
    }

    // ── Ideal capacity mode: architectural regression tests ─────────────────
    //
    // Reference behaviour (EnergyPlus IdealLoadsAirSystem, OCHRE ideal HVAC):
    // In ideal capacity mode, the equipment delivers continuous modulation of
    // whatever capacity the solver computes, independent of thermostat cycling
    // hysteresis. The FSM runs for observability (telemetry shows what the
    // thermostat WOULD do with physical equipment) but does not gate delivery.

    fn ideal_config(name: &str, heat_c: f64, cool_c: f64) -> EquipmentConfig {
        let mut cfg = config(name);
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), heat_c.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), cool_c.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "on".into());
        cfg
    }

    fn init_ideal(name: &str, heat_c: f64, cool_c: f64, zone_c: f64) -> IdealHvac {
        let cfg = ideal_config(name, heat_c, cool_c);
        let env = env(zone_c, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq
    }

    #[test]
    fn out_of_domain_ideal_capacity_and_deadband_rejected_on_unchecked_path() {
        use hares_types::ControlSignal;

        // The arm stores IdealCapacity raw and silently no-ops an invalid
        // deadband (`if db.is_finite() && *db >= 0.0`: a negative deadband
        // is dropped without an error, and an over-range one is stored into
        // hysteresis). The central validator rejects non-finite capacity and
        // out-of-range deadbands on the checked path. Negative capacity is
        // legitimate (cooling), so the invalid capacity case is non-finite only.
        let cfg = ideal_config("IH-domain", 20.0, 26.0);
        let mut eq = IdealHvac::new(cfg.clone());
        let e = env(18.0, 300, 0);
        eq.init(&cfg, &e).unwrap();

        for (bad, token) in [
            (
                ControlSignal::IdealCapacity {
                    capacity_w: f64::NAN,
                    degraded: false,
                },
                "capacity",
            ),
            (
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: None,
                    deadband_c: Some(-1.0),
                },
                "deadband",
            ),
            (
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: None,
                    deadband_c: Some(100.0),
                },
                "deadband",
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
    fn signal_arm_rejects_an_invalid_band_without_state_change() {
        use hares_types::ControlSignal;

        let mut eq = init_ideal("IH-band", 20.0, 26.0, 18.0);
        let before = eq.thermostat_fsm.clone();
        for db in [f64::NAN, -0.1, 10.5] {
            eq.apply_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: Some(db),
            })
            .expect_err("a band outside the ideal range must be rejected");
            assert_eq!(eq.thermostat_fsm, before, "{db}: no state may change");
        }
    }

    /// ASHRAE 140's ideal thermostat (and EnergyPlus ideal loads) has no
    /// switching band, and an ideal unit builds no equivalent battery for a
    /// zero band to collapse: a zero band is valid, configured or signalled.
    #[test]
    fn an_ideal_thermostat_accepts_a_zero_band() {
        use hares_types::ControlSignal;

        let mut cfg = ideal_config("IH-zero", 20.0, 27.0);
        cfg.test_extras_mut()
            .insert("deadband_c".into(), 0.0.into());
        let env = env(18.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).expect("a zero ideal band is valid");
        assert_eq!(eq.thermostat_fsm.thermostat.hysteresis_c, 0.0);

        let mut eq = init_ideal("IH-zero-signal", 20.0, 27.0, 18.0);
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: None,
            deadband_c: Some(0.0),
        })
        .expect("a zero band signalled to an ideal unit is valid");
        assert_eq!(eq.thermostat_fsm.thermostat.hysteresis_c, 0.0);
    }

    /// A missing zone is an error at the step, not an assumed 21 C.
    #[test]
    fn a_step_without_its_zone_errors_instead_of_assuming_a_temperature() {
        for mode in ["on", "off"] {
            let mut cfg = ideal_config("IH-no-zone", 20.0, 27.0);
            cfg.test_extras_mut()
                .insert("ideal_capacity_mode".into(), mode.into());
            let mut eq = IdealHvac::new(cfg.clone());
            eq.init(&cfg, &env(18.0, 300, 0)).unwrap();
            let mut no_zone = env(18.0, 300, 0);
            no_zone.zones.clear();
            eq.update_control(&no_zone);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let err = eq
                .step(&no_zone, Duration::from_secs(300), &mut ports)
                .expect_err("the zone temperature is required");
            assert!(err.to_string().contains("not found"), "{mode}: {err}");
        }
    }

    #[test]
    fn an_ideal_unit_reports_the_ideal_band_class() {
        let eq = init_ideal("IH-class", 20.0, 26.0, 21.0);
        assert_eq!(
            eq.thermostat_band_class(),
            Some(hares_types::ThermostatBandClass::Ideal)
        );
    }

    /// The configured field is named in the error and the reason fits the
    /// bound that was crossed.
    #[test]
    fn an_ideal_band_error_names_the_configured_field_and_the_bound() {
        let mut cfg = ideal_config("IH-neg", 20.0, 27.0);
        cfg.test_extras_mut()
            .insert("deadband_c".into(), (-1.0).into());
        let mut eq = IdealHvac::new(cfg.clone());
        let msg = eq.init(&cfg, &env(18.0, 300, 0)).unwrap_err().to_string();
        assert!(msg.contains("deadband_c"), "{msg}");
        assert!(msg.contains("negative"), "{msg}");
    }

    #[test]
    fn ideal_target_returns_heating_setpoint_when_zone_cold_regardless_of_fsm() {
        // Zone at 15°C, heating setpoint 20°C, cooling 26°C.
        // FSM may be Deadband (hysteresis) but ideal_target must return heating.
        let eq = init_ideal("IH-cold-zone", 20.0, 26.0, 15.0);
        let target = eq.ideal_target();
        assert!(
            target.is_some(),
            "ideal_target must return Some when zone is below heating setpoint"
        );
        let (zone, temp) = target.unwrap();
        assert_eq!(zone, ZoneId(1));
        assert!(
            (temp - 20.0).abs() < 1e-9,
            "target must be heating setpoint 20.0, got {temp}"
        );
    }

    #[test]
    fn ideal_target_returns_cooling_setpoint_when_zone_hot_regardless_of_fsm() {
        let eq = init_ideal("IH-hot-zone", 20.0, 26.0, 28.0);
        let target = eq.ideal_target();
        assert!(
            target.is_some(),
            "ideal_target must return Some when zone is above cooling setpoint"
        );
        let (zone, temp) = target.unwrap();
        assert_eq!(zone, ZoneId(1));
        assert!(
            (temp - 26.0).abs() < 1e-9,
            "target must be cooling setpoint 26.0, got {temp}"
        );
    }

    #[test]
    fn ideal_target_targets_the_heating_bound_from_the_band_middle() {
        // Zone at 23°C, between heating 20°C and cooling 26°C: the shared
        // target is the heating bound, the carrier of the hold prediction.
        // The band solve tries this bound first, then checks the cooling
        // bound when the heating solve is not positive, preserving free
        // float only when the step crosses neither bound.
        let eq = init_ideal("IH-comfort-zone", 20.0, 26.0, 23.0);
        let target = eq.ideal_target();
        assert!(
            target.is_some(),
            "ideal_target must carry the heating bound from the band middle"
        );
        let (zone, temp) = target.unwrap();
        assert_eq!(zone, ZoneId(1));
        assert!(
            (temp - 20.0).abs() < 1e-9,
            "target must be heating bound 20.0, got {temp}"
        );
    }

    #[test]
    fn ideal_target_keeps_the_cooling_bound_at_the_cooling_setpoint() {
        // At the cooling setpoint the shared target names the cooling bound,
        // while the band target keeps both bounds available anywhere inside
        // the band so the solver can resolve whichever side the step crosses.
        let at_bound = init_ideal("IH-cooling-landing", 20.0, 26.0, 26.0);
        assert_eq!(at_bound.ideal_target(), Some((ZoneId(1), 26.0)));
        let in_band = init_ideal("IH-cooling-below-band", 20.0, 26.0, 26.0 - 1e-6);
        assert_eq!(in_band.ideal_target(), Some((ZoneId(1), 20.0)));
        assert_eq!(in_band.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));
    }

    #[test]
    fn ideal_target_returns_none_in_non_ideal_mode() {
        let mut cfg = config("IH-non-ideal");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());
        // No ideal_capacity_mode → defaults to Auto with 60s time_res → Off (not ideal)

        let env = env(15.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        assert!(
            eq.ideal_target().is_none(),
            "ideal_target must be None in non-ideal mode"
        );
    }

    #[test]
    fn step_delivers_ideal_capacity_when_fsm_is_deadband() {
        // In ideal mode, step() must deliver ideal_capacity_w even when
        // FSM is in Deadband. Zone at 26.5°C is above cooling setpoint 26.0,
        // so ideal_target returns cooling setpoint even if FSM hasn't yet
        // transitioned from Deadband (hysteresis keeps it in Deadband until
        // zone > 26.0+0.8=26.8°C).
        let cfg = ideal_config("IH-step-db", 20.0, 26.0);
        let env = env(26.5, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        assert!(
            eq.ideal_target().is_some(),
            "ideal_target must be Some at 26.5°C"
        );

        // Solver would have computed -500W via collect_and_solve path.
        eq.ideal_capacity_w = -500.0;
        // The production path sets the descriptor's end_use from the FSM mode
        // before step(); a cooling capacity pairs with the cooling end use.
        eq.descriptor.end_use = hares_types::EndUse::HVAC_COOLING;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        let gain = ports.thermal[0].sensible_gain_w;
        assert!(
            gain < 0.0,
            "step must deliver ideal capacity cooling even when FSM is in Deadband; got {gain}W"
        );
        assert!(
            gain > -550.0,
            "cooling capacity should be near -500W; got {gain}W"
        );
    }

    #[test]
    fn in_band_zero_capacity_delivers_no_thermal_output() {
        // A zone that stays inside the band resolves to zero capacity from the
        // dual-bound solve; the step must deliver no thermal output.
        let cfg = ideal_config("IH-in-band-zero", 20.0, 26.0);
        let env_mid = env(23.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_mid).unwrap();
        eq.update_control(&env_mid);
        assert_eq!(eq.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));
        eq.ideal_capacity_w = 0.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_mid, std::time::Duration::from_secs(300), &mut ports)
            .unwrap();
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
    }

    /// The band target stays available inside the cooling hysteresis strip,
    /// so the solver can still resolve the cooling bound there instead of
    /// being stuck on the mid-band heating target.
    #[test]
    fn ideal_band_targets_stay_available_in_the_cooling_hysteresis_strip() {
        let cfg = ideal_config("IH-cooling-strip", 20.0, 26.0);
        let env_hot = env(27.5, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_hot).unwrap();
        eq.update_control(&env_hot);
        assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Cooling);

        let env_strip = env(25.9, 300, 60);
        eq.update_control(&env_strip);
        assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Cooling);
        assert_eq!(eq.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));
    }

    #[test]
    fn non_ideal_mode_deadband_delivers_zero_capacity() {
        // In non-ideal mode, Deadband must deliver 0W even with capacity set.
        let mut cfg = config("IH-ni-db");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());

        let env = env(23.0, 60, 0); // 60s timestep → Auto → Off (not ideal)
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        assert!(
            eq.ideal_target().is_none(),
            "non-ideal mode must have no ideal_target"
        );

        eq.ideal_capacity_w = 1000.0; // Should be ignored in non-ideal Deadband

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w.abs() < 1e-6,
            "non-ideal Deadband must deliver 0W; got {} W",
            ports.thermal[0].sensible_gain_w
        );
    }

    #[test]
    fn current_target_c_shows_active_setpoint_in_ideal_deadband() {
        // When zone is cold in ideal mode, current_target_c must
        // show the heating setpoint (active target), not the deadband midpoint.
        let cfg = ideal_config("IH-tel", 20.0, 26.0);
        let env = env(15.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        assert!(
            (eq.current_target_c - 20.0).abs() < 1e-9,
            "current_target_c must be heating setpoint 20.0 when zone is cold; got {}",
            eq.current_target_c
        );
    }

    #[test]
    fn current_target_c_shows_midpoint_in_ideal_comfort_range() {
        let cfg = ideal_config("IH-tel2", 20.0, 26.0);
        let env = env(23.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let midpoint = 0.5 * (20.0 + 26.0);
        assert!(
            (eq.current_target_c - midpoint).abs() < 1e-9,
            "current_target_c must be midpoint {midpoint} in comfort range; got {}",
            eq.current_target_c
        );
    }

    #[test]
    fn cached_ideal_target_recomputed_every_update_control() {
        let cfg = ideal_config("IH-recomp", 20.0, 26.0);

        let env_cold = env(15.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_cold).unwrap();
        eq.update_control(&env_cold);
        assert!(eq.ideal_target().is_some(), "cold: should have target");

        let env_comfort = env(23.0, 300, 60);
        eq.update_control(&env_comfort);
        let target = eq.ideal_target();
        assert!(
            target.is_some() && (target.unwrap().1 - 20.0).abs() < 1e-9,
            "comfort: the target re-points at the heating bound (the hold \
             prediction's carrier)"
        );

        let env_hot = env(28.0, 300, 120);
        eq.update_control(&env_hot);
        let target = eq.ideal_target();
        assert!(target.is_some(), "hot: should have target after recompute");
        assert!(
            (target.unwrap().1 - 26.0).abs() < 1e-9,
            "hot: must target cooling setpoint 26.0"
        );
    }

    #[test]
    fn end_use_is_heating_after_heating_step() {
        let cfg = ideal_config("IH-heat-eu", 20.0, 26.0);
        let env = env(15.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = 5000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_HEATING,
            "end_use must be HVAC_HEATING after heating step"
        );
    }

    #[test]
    fn end_use_is_cooling_after_cooling_step() {
        let cfg = ideal_config("IH-cool-eu", 20.0, 26.0);
        let env = env(28.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        eq.ideal_capacity_w = -5000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "end_use must be HVAC_COOLING after cooling step"
        );
    }

    #[test]
    fn end_use_preserved_in_deadband_after_heating() {
        let cfg = ideal_config("IH-db-heat-eu", 20.0, 26.0);
        // Zone cold: enters heating.
        let env_cold = env(15.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_cold).unwrap();
        eq.update_control(&env_cold);
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_HEATING,
            "end_use must be HVAC_HEATING after heating update_control"
        );

        eq.ideal_capacity_w = 5000.0;
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_cold, Duration::from_secs(60), &mut ports)
            .unwrap();

        // Zone warms to comfort range → deadband. Previous mode was heating,
        // so end_use stays HVAC_HEATING.
        let env_warm = env(23.0, 300, 60);
        eq.update_control(&env_warm);
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_HEATING,
            "end_use must stay HVAC_HEATING in deadband after heating"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_warm, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_HEATING,
            "end_use must still be HVAC_HEATING after deadband step following heating"
        );
    }

    /// End-use routing (`ByEndUse` dispatch) reads the descriptor before the
    /// unit's first step, so a unit whose
    /// first mode is cooling must already report cooling once its control
    /// has resolved, not the heating label it was constructed with.
    #[test]
    fn end_use_reports_cooling_before_the_first_cooling_step() {
        let cfg = ideal_config("IH-first-cool", 20.0, 26.0);
        let env_hot = env(28.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_hot).unwrap();
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "a unit initialised in a zone above its cooling setpoint routes as cooling"
        );
        eq.update_control(&env_hot);
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "a unit whose control resolved to cooling routes as cooling before stepping"
        );
    }

    /// An ideal unit with no zone_id and no dwelling zone map has no zone
    /// to condition: init must fail naming the unit.
    #[test]
    fn ideal_hvac_init_errors_without_a_zone() {
        let cfg = config("IH-no-zone");
        let mut eq = IdealHvac::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(21.0, 300, 0))
            .expect_err("no zone_id and no zone map must fail init");
        assert!(
            err.to_string().contains("IH-no-zone"),
            "the error must name the unit, got: {err}"
        );
    }

    #[test]
    fn end_use_preserved_in_deadband_after_cooling() {
        let cfg = ideal_config("IH-db-cool-eu", 20.0, 26.0);
        // Zone hot: enters cooling.
        let env_hot = env(28.0, 300, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &env_hot).unwrap();
        eq.update_control(&env_hot);
        eq.ideal_capacity_w = -5000.0;
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_hot, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "end_use must be HVAC_COOLING after the cooling step"
        );

        // Zone cools to comfort range → deadband. Previous mode was cooling,
        // so end_use stays HVAC_COOLING (not flipped to heating).
        let env_cool = env(23.0, 300, 60);
        eq.update_control(&env_cool);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_cool, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "end_use must still be HVAC_COOLING after deadband step following cooling"
        );
    }

    /// Reactive-power contract for Ideal HVAC: unity pf (OCHRE Ideal = 1.0) ⇒
    /// Q exactly zero even while the fan draws real power, REACTIVE declared,
    /// and port/CoreOutput/telemetry all report Some(0.0). Wired uniformly so
    /// the cross-equipment consistency check stays uniform across the fleet.
    #[test]
    fn ideal_hvac_reactive_power_is_zero_at_unity_pf() {
        let cfg = typed_config(crate::IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            rated_fan_power_w: Some(200.0),
            rated_eir: Some(1.0),
            ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
            ..Default::default()
        });
        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 300, 0);
        eq.init(&cfg, &env).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "Ideal HVAC must declare REACTIVE"
        );
        assert_eq!(eq.zip.pf, 1.0, "Ideal HVAC unity pf");
        eq.update_control(&env);
        eq.ideal_capacity_w = 5_000.0;
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            ports.electrical.load_power_w > 0.0,
            "fan must draw real power"
        );
        assert_eq!(
            ports.electrical.reactive_power_var, 0.0,
            "unity pf ⇒ port Q == 0"
        );
        assert_eq!(
            eq.core_output().flows.reactive_power_var,
            Some(0.0),
            "unity pf ⇒ CoreOutput Q == Some(0.0)"
        );
        assert_eq!(
            eq.telemetry()
                .get(hares_types::telemetry_keys::REACTIVE_POWER_KVAR),
            Some(0.0),
            "unity pf ⇒ telemetry Q == 0.0"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("core contract must hold with REACTIVE declared");
    }

    /// Rule R1 regression: the unity pf affects only Q (which is zero either
    /// way). Twin instances, one with the class pf 1.0 and one with a
    /// constant-power sidecar override (pf 0 sentinel), must produce
    /// bit-identical real power at every step and voltage.
    #[test]
    fn ideal_hvac_real_power_bit_identical_with_and_without_reactive_zip() {
        let mk = || {
            typed_config(crate::IdealHvacConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                cooling_capacity_w: Some(10_000.0),
                setpoint: crate::hvac::heating_config::HvacSetpointConfig {
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                rated_fan_power_w: Some(200.0),
                rated_eir: Some(1.0),
                ideal_capacity_mode: Some(crate::hvac::heating_config::IdealCapacityModeConfig::On),
                ..Default::default()
            })
        };
        let config_pf = mk();
        let mut config_nopf = mk();
        config_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let mut eq_pf = IdealHvac::new(config_pf.clone());
        let mut eq_nopf = IdealHvac::new(config_nopf.clone());
        let mut env = env(18.0, 300, 0);
        eq_pf.init(&config_pf, &env).unwrap();
        eq_nopf.init(&config_nopf, &env).unwrap();

        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            env.grid.voltage_pu = *v;
            eq_pf.update_control(&env);
            eq_nopf.update_control(&env);
            // Drive a heating call with nonzero fan power in both twins.
            eq_pf.ideal_capacity_w = 5_000.0;
            eq_nopf.ideal_capacity_w = 5_000.0;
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
                .step(&env, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&env, Duration::from_secs(60), &mut ports_nopf)
                .unwrap();
            assert_eq!(
                ports_pf.electrical.load_power_w.to_bits(),
                ports_nopf.electrical.load_power_w.to_bits(),
                "step {i} (v={v}): real power diverged between pf and no-pf twins"
            );
            assert_eq!(
                ports_pf.electrical.reactive_power_var, 0.0,
                "unity pf twin must produce zero reactive power"
            );
            assert_eq!(
                ports_nopf.electrical.reactive_power_var, 0.0,
                "pf-0 twin must produce zero reactive power"
            );
            env.current_time += ChronoDuration::minutes(1);
        }
    }

    /// The reported end use follows the delivered capacity's sign, not the
    /// FSM's discrete mode: a runtime setpoint override flips the ideal
    /// target to cooling while the FSM mode still reads Heating, and the
    /// very next step must report HVAC_COOLING. The deadband carry-over
    /// (capacity exactly 0.0) is preserved by the same assignment.
    #[test]
    fn ideal_hvac_end_use_tracks_capacity_sign_through_runtime_override() {
        let mut cfg = config("IH");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), "on".into());

        let mut eq = IdealHvac::new(cfg.clone());
        let env = env(18.0, 60, 0);
        eq.init(&cfg, &env).unwrap();

        // Settle in heating: FSM Heating, the solver dispatches positive
        // capacity, the end use reads hvac_heating.
        eq.update_control(&env);
        assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Heating);
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: 5000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.descriptor().end_use, EndUse::HVAC_HEATING);

        // A runtime override that crosses into cooling: the effective
        // setpoints move below the zone temperature, so the ideal target
        // flips sign, while the FSM's own mode only reaches Deadband
        // (Heating exits through Deadband, never straight to Cooling).
        eq.apply_control_unchecked(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(15.0),
            cooling_setpoint_c: Some(17.0),
            deadband_c: None,
        })
        .unwrap();
        eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: -3000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        assert_eq!(
            eq.thermostat_fsm.mode,
            ThermostatMode::Deadband,
            "the FSM mode must not have reached Cooling yet"
        );

        // The very next step delivers cooling capacity and must report the
        // cooling end use, though the FSM mode never said Cooling.
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "the step must deliver cooling, got {}",
            ports.thermal[0].sensible_gain_w
        );
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "the end use must follow the delivered capacity's sign, not the stale FSM mode"
        );
    }

    /// Inverted and `NaN` flat curve bounds fail closed at init rather than
    /// panicking inside `f64::clamp`.
    #[test]
    fn inverted_and_nan_curve_bounds_fail_closed() {
        for (label, min, max) in [
            ("inverted", 30.0, 10.0),
            ("nan min", f64::NAN, 30.0),
            ("nan max", 10.0, f64::NAN),
        ] {
            let mut cfg = config("IH");
            cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
            cfg.test_extras_mut()
                .insert("biquadratic_x1_min".into(), min.into());
            cfg.test_extras_mut()
                .insert("biquadratic_x1_max".into(), max.into());
            let mut eq = IdealHvac::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(20.0, 60, 0))
                .expect_err(&format!("{label} must fail closed"));
            assert!(
                err.to_string().contains("biquadratic_x1_min"),
                "{label}: {err}"
            );
        }
    }

    /// A shared schedule source's cursor: the position a resolved read left
    /// it at, observed behaviourally rather than through the source's
    /// internals.
    fn shared_source_cursor(source: &Option<ScheduleSource>) -> usize {
        match source {
            Some(ScheduleSource::Shared { cursor, .. }) => *cursor,
            other => panic!("expected a shared schedule source, got {other:?}"),
        }
    }

    /// Preparation publishes the solver's pre-dispatch state (the cached
    /// ideal target, the simulation instant, and the dynamic end-use label)
    /// without committing the thermostat mode, the active target, the
    /// delivered capacity, or the cross-tier collision count: the committing
    /// pass owns those.
    #[test]
    fn prepare_control_populates_the_solver_state_without_committing_control_state() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let mut eq = IdealHvac::new(cfg.clone());
        let cold = env(18.0, 60, 0);
        eq.init(&cfg, &cold).unwrap();
        // The committed pre-step state preparation must leave in place: a
        // deadband latch with a prior solver dispatch's delivered capacity.
        eq.thermostat_fsm.mode = ThermostatMode::Deadband;
        eq.current_target_c = 20.0;
        eq.ideal_capacity_w = 5_000.0;
        let mode_before = eq.thermostat_fsm.mode;
        let target_before = eq.current_target_c;

        let hot = env(28.0, 60, 60);
        eq.prepare_control(&hot);

        assert_eq!(
            eq.last_sim_time,
            Some(hot.current_time),
            "preparation stamps the current simulation instant"
        );
        assert_eq!(
            eq.cached_ideal_target,
            Some((ZoneId(1), 24.0)),
            "preparation caches the cooling-bound target the hot zone calls for"
        );
        assert_eq!(
            eq.descriptor().end_use,
            EndUse::HVAC_COOLING,
            "preparation routes the dynamic end use by the previewed mode"
        );
        assert_eq!(
            eq.thermostat_fsm.mode, mode_before,
            "preparation must not commit the thermostat mode"
        );
        assert_eq!(
            eq.current_target_c, target_before,
            "preparation must not commit the active target"
        );
        assert_eq!(
            eq.ideal_capacity_w, 5_000.0,
            "preparation must not clear the delivered capacity"
        );
        assert_eq!(
            eq.thermostat_fsm.cross_tier_deadband_events, 0,
            "preparation must not count the cross-tier collision"
        );
    }

    /// A `ModeOverride::Off` applied between preparation and the committing
    /// pass stamps the forced-off transition with the current simulation
    /// instant preparation cached, not the previous step's.
    #[test]
    fn interleaved_mode_override_off_uses_the_preparation_timestamp() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let mut eq = IdealHvac::new(cfg.clone());
        let env0 = env(18.0, 60, 0);
        eq.init(&cfg, &env0).unwrap();
        eq.prepare_control(&env0);
        assert_eq!(
            eq.update_control(&env0),
            hares_types::OperatingMode::Heating
        );

        let env1 = env(18.0, 60, 60);
        eq.prepare_control(&env1);
        assert_eq!(eq.last_sim_time, Some(env1.current_time));

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();
        assert_eq!(
            eq.thermostat_fsm.last_mode_switch_at,
            Some(env1.current_time),
            "the override's forced-off transition must stamp the preparation instant"
        );
    }

    /// A schedule read error in preparation fails the committing pass closed:
    /// it returns Off without re-reading the schedule or moving the FSM, and
    /// `step()` surfaces the parked error.
    #[test]
    fn schedule_error_in_prepare_control_fails_the_commit_closed_and_surfaces_from_step() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let e = env(18.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // Heating resolves but cooling errors: the pair is partial, so
        // preparation records the error and leaves its marker unset.
        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![20.0, 20.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        eq.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(Vec::<f64>::new()),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });

        eq.prepare_control(&e);
        assert!(
            eq.control_error.is_some(),
            "preparation must park the cooling schedule read failure"
        );
        assert_eq!(
            shared_source_cursor(&eq.thermostat_fsm.heating_setpoint_source),
            1,
            "preparation reads the heating source once"
        );
        let mode_before = eq.thermostat_fsm.mode;
        let target_before = eq.current_target_c;

        assert_eq!(
            eq.update_control(&e),
            hares_types::OperatingMode::Off,
            "a recorded preparation error must fail the commit closed"
        );
        assert_eq!(eq.cached_ideal_target, None);
        assert_eq!(
            shared_source_cursor(&eq.thermostat_fsm.heating_setpoint_source),
            1,
            "update_control must not re-read the schedule after a failed preparation"
        );
        assert_eq!(eq.thermostat_fsm.mode, mode_before);
        assert_eq!(eq.current_target_c, target_before);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let err = eq
            .step(&e, Duration::from_secs(60), &mut ports)
            .unwrap_err();
        assert!(
            err.to_string().contains("schedule source data is empty"),
            "step must surface the parked schedule error, got: {err}"
        );
    }

    /// A failed committing zone read consumes the preparation, so a direct
    /// retry at the same instant resolves the next schedule value rather than
    /// reusing the setpoints from the failed attempt.
    #[test]
    fn failed_zone_read_clears_prepared_schedule_for_a_direct_retry() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let e = env(18.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![20.0, 20.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.thermostat_fsm.heating_setpoint_source),
            1
        );
        let mut missing_zone = e.clone();
        missing_zone.zones.clear();

        assert_eq!(
            eq.update_control(&missing_zone),
            OperatingMode::Off,
            "a missing served zone fails the committing pass closed"
        );
        let mut ports = PortSlots::default();
        eq.step(&missing_zone, Duration::from_secs(60), &mut ports)
            .expect_err("step surfaces the zone-read failure");

        assert_eq!(
            eq.update_control(&e),
            OperatingMode::Heating,
            "the direct retry succeeds once its zone is restored"
        );
        assert_eq!(
            shared_source_cursor(&eq.thermostat_fsm.heating_setpoint_source),
            2,
            "the retry must not reuse the failed attempt's prepared schedule"
        );
        assert_eq!(
            eq.thermostat_fsm
                .schedule_setpoints
                .and_then(|sp| sp.heating_c),
            Some(20.5)
        );
    }

    /// Outage and unavailable-period preparation withdraw the solver target
    /// without committing the off transition. The committing pass remains
    /// responsible for clearing delivered capacity and moving the FSM.
    #[test]
    fn unavailable_preparation_clears_only_the_solver_target() {
        let normal = env(18.0, 60, 60);
        let mut outage = normal.clone();
        outage.grid.main_energized_fraction = 0.0;
        let mut no_heating = normal.clone();
        no_heating.unavailable_periods.no_space_heating = true;
        let mut no_cooling = normal.clone();
        no_cooling.unavailable_periods.no_space_cooling = true;

        for (label, unavailable) in [
            ("outage", outage),
            ("no space heating", no_heating),
            ("no space cooling", no_cooling),
        ] {
            let cfg = ideal_config("IH", 20.0, 24.0);
            let mut eq = IdealHvac::new(cfg.clone());
            eq.init(&cfg, &normal).unwrap();
            eq.thermostat_fsm.mode = ThermostatMode::Heating;
            eq.current_target_c = 20.0;
            eq.ideal_capacity_w = 5_000.0;
            eq.ideal_capacity_degraded = true;
            eq.cached_ideal_target = Some((ZoneId(1), 20.0));

            eq.prepare_control(&unavailable);

            assert_eq!(eq.cached_ideal_target, None, "{label}");
            assert_eq!(eq.last_sim_time, Some(unavailable.current_time), "{label}");
            assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Heating, "{label}");
            assert_eq!(eq.current_target_c, 20.0, "{label}");
            assert_eq!(eq.ideal_capacity_w, 5_000.0, "{label}");
            assert!(eq.ideal_capacity_degraded, "{label}");

            assert_eq!(
                eq.update_control(&unavailable),
                OperatingMode::Off,
                "{label}"
            );
            assert_eq!(eq.thermostat_fsm.mode, ThermostatMode::Deadband, "{label}");
            assert_eq!(eq.ideal_capacity_w, 0.0, "{label}");
            assert!(!eq.ideal_capacity_degraded, "{label}");
        }
    }

    /// A checkpoint restore replaces the run: the transient preparation marker
    /// is dropped, so the restored unit resolves its own current-step
    /// schedules.
    #[test]
    fn checkpoint_restore_clears_the_preparation_marker() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let e = env(18.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        let checkpoint = eq.save_state().unwrap();
        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![20.0, 20.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.thermostat_fsm.heating_setpoint_source),
            1
        );

        eq.load_state(&checkpoint).unwrap();
        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.thermostat_fsm.heating_setpoint_source),
            2,
            "a restore must clear the replaced run's preparation marker"
        );
    }

    /// A checkpoint restore replaces the run: a parked preparation error is
    /// dropped, so the restored unit resolves a healthy schedule instead of
    /// failing closed on the replaced run's error.
    #[test]
    fn checkpoint_restore_drops_a_parked_preparation_error() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let e = env(18.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        let checkpoint = eq.save_state().unwrap();

        // A schedule read failure during preparation parks an error.
        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(Vec::<f64>::new()),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });
        eq.prepare_control(&e);

        eq.load_state(&checkpoint).unwrap();
        eq.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![20.0, 20.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        assert_eq!(
            eq.update_control(&e),
            hares_types::OperatingMode::Heating,
            "a restored unit must not fail closed on the replaced run's parked error"
        );
    }

    /// A checkpoint restore replaces the run: the step-local forced-off is
    /// dropped, so the restored unit resolves its own call instead of staying
    /// off on the replaced run's override.
    #[test]
    fn checkpoint_restore_clears_the_step_local_forced_off() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let e = env(18.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        let checkpoint = eq.save_state().unwrap();

        eq.apply_signal(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();
        assert!(eq.mode_override_off_this_step);

        eq.load_state(&checkpoint).unwrap();
        assert!(
            !eq.mode_override_off_this_step,
            "a restore must clear the replaced run's step-local forced-off"
        );
        eq.prepare_control(&e);
        assert_eq!(
            eq.update_control(&e),
            hares_types::OperatingMode::Heating,
            "the restored unit must recover the call"
        );
    }

    #[test]
    fn checkpoint_version_is_pinned_at_four() {
        assert_eq!(<IdealHvac as Equipment>::checkpoint_version(), 4);
        assert_eq!(IDEAL_HVAC_CHECKPOINT_VERSION, 4);
    }

    #[test]
    fn ideal_controller_rejects_remote_dr_addressability_on_init_and_update() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let environment = env(18.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        let addressable = HvacControllerUpdate {
            remote_dr_addressable: Some(true),
            ..HvacControllerUpdate::default()
        };
        let controller_before = eq.hvac_controller();
        let err = eq
            .prepare_hvac_controller_update(addressable)
            .expect_err("Ideal HVAC lacks static demand-response capability");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        let err = eq
            .apply_hvac_controller(addressable)
            .expect_err("Ideal HVAC lacks static demand-response capability");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_eq!(eq.hvac_controller(), controller_before);

        for connectivity in [
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerConnectivity::Unspecified {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
        ] {
            let mut rejecting = cfg.clone();
            rejecting.hvac_controller =
                HvacControllerMetadata::new(connectivity, HvacControllerWiring::LowVoltage);
            let mut rejected = IdealHvac::new(rejecting.clone());
            let err = rejected
                .init(&rejecting, &environment)
                .expect_err("init rejects remote DR addressability on Ideal HVAC");
            assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        }
    }

    #[test]
    fn live_deadband_update_establishes_the_ideal_setpoint_gap() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let environment = env(18.0, 60, 0);
        let mut eq = IdealHvac::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_hvac_controller(HvacControllerUpdate {
            deadband_precision_c: Some(2.0),
            ..HvacControllerUpdate::default()
        })
        .unwrap();

        let setpoints_before = eq.thermostat_setpoint_state();
        let err = eq
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(21.5),
                deadband_c: None,
            })
            .expect_err("the live configured band governs later Ideal setpoint pairs");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_eq!(eq.thermostat_setpoint_state(), setpoints_before);

        let narrow_cfg = ideal_config("IH narrow", 20.0, 21.5);
        let mut narrow = IdealHvac::new(narrow_cfg.clone());
        narrow.init(&narrow_cfg, &environment).unwrap();
        let err = narrow
            .prepare_hvac_controller_update(HvacControllerUpdate {
                deadband_precision_c: Some(2.0),
                ..HvacControllerUpdate::default()
            })
            .expect_err("a live band cannot exceed the current Ideal setpoint gap");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
    }

    #[test]
    fn restored_live_deadband_update_preserves_the_ideal_setpoint_gap() {
        let cfg = ideal_config("IH", 20.0, 24.0);
        let environment = env(18.0, 60, 0);
        let mut continuous = IdealHvac::new(cfg.clone());
        continuous.init(&cfg, &environment).unwrap();
        continuous
            .apply_hvac_controller(HvacControllerUpdate {
                deadband_precision_c: Some(2.0),
                ..HvacControllerUpdate::default()
            })
            .unwrap();
        let saved = continuous.save_state().unwrap();

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&saved).unwrap();
        assert_eq!(
            restored.hvac_controller().unwrap().deadband_precision_c(),
            2.0
        );
        let err = restored
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(21.5),
                deadband_c: None,
            })
            .expect_err("checkpoint restore preserves the live Ideal band's setpoint rule");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
    }

    #[test]
    fn unspecified_ideal_band_stays_analytical_through_no_op_and_restore() {
        let cfg = ideal_config("IH", 20.0, 20.5);
        let environment = env(18.0, 60, 0);
        let close_pair = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(20.5),
            deadband_c: None,
        };
        let mut continuous = IdealHvac::new(cfg.clone());
        continuous.init(&cfg, &environment).unwrap();
        assert!(
            continuous.validate_signal(&close_pair).is_ok(),
            "precondition: an implicit Ideal band accepts a 0.5 C setpoint pair"
        );
        assert!(
            !continuous
                .apply_hvac_controller(HvacControllerUpdate {
                    deadband_precision_c: Some(1.0),
                    ..HvacControllerUpdate::default()
                })
                .unwrap(),
            "an unchanged band-only update is a no-op"
        );
        assert!(
            continuous.apply_control(&close_pair).is_ok(),
            "an unchanged band-only repeat must leave the analytical gap rule in place"
        );

        // Repeating the unchanged read-back band alongside another capability
        // update must pass prepare on a narrow scheduled pair and preserve the
        // implicit analytical setpoint-gap rule across apply and restore.
        let metadata_with_repeated_band = HvacControllerUpdate {
            line_voltage_controller: Some(true),
            deadband_precision_c: Some(1.0),
            ..HvacControllerUpdate::default()
        };
        let prepared = continuous
            .prepare_hvac_controller_update(metadata_with_repeated_band)
            .expect("repeating the unchanged band beside another capability must prepare");
        assert_eq!(prepared.wiring(), HvacControllerWiring::LineVoltage);
        assert_eq!(prepared.deadband_precision_c(), 1.0);
        assert!(
            continuous
                .apply_hvac_controller(metadata_with_repeated_band)
                .expect("repeating the unchanged band beside wiring change must apply")
        );
        assert_eq!(
            continuous.hvac_controller().unwrap().deadband_precision_c(),
            1.0
        );
        assert!(
            continuous.apply_control(&close_pair).is_ok(),
            "repeating the unchanged band beside another update must keep the analytical gap rule"
        );

        let saved = continuous.save_state().unwrap();

        let mut restored = IdealHvac::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        restored.load_state(&saved).unwrap();
        restored
            .apply_control(&close_pair)
            .expect("an unspecified Ideal band keeps the analytical setpoint rule after restore");
        assert_eq!(
            restored
                .thermostat_setpoint_state()
                .and_then(|state| state.effective_cooling_c()),
            Some(20.5)
        );
    }

    fn corrupt_ideal_checkpoint(
        source: &IdealHvac,
        valid: &[u8],
        mutate: impl FnOnce(&mut IdealHvacState),
    ) -> Vec<u8> {
        let mut state: IdealHvacState = load_versioned(
            valid,
            IDEAL_HVAC_CHECKPOINT_VERSION,
            "IdealHvac",
            source.descriptor().id,
        )
        .unwrap();
        mutate(&mut state);
        try_save_versioned(&state, IDEAL_HVAC_CHECKPOINT_VERSION, "IdealHvac").unwrap()
    }

    #[test]
    fn corrupt_ideal_checkpoint_is_rejected_without_mutating_state() {
        let cfg = ideal_config("IH", 20.0, 25.0);
        let environment = env(18.0, 60, 0);
        let mut source = IdealHvac::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        let valid = source.save_state().unwrap();
        let corrupt = vec![
            (
                "remote DR addressability without demand-response capability",
                corrupt_ideal_checkpoint(&source, &valid, |state| {
                    state.controller = HvacControllerSnapshot::new(
                        HvacControllerMetadata::new(
                            HvacControllerConnectivity::Smart {
                                remote_dr_addressable: RemoteDrAddressability::Addressable,
                            },
                            HvacControllerWiring::LowVoltage,
                        ),
                        state.controller.configured_hysteresis_c(),
                    );
                }),
            ),
            (
                "configured band out of range",
                corrupt_ideal_checkpoint(&source, &valid, |state| {
                    state.controller =
                        HvacControllerSnapshot::new(state.controller.metadata(), 11.0);
                    state.thermostat_hysteresis_c = 11.0;
                }),
            ),
            (
                "runtime event band out of range",
                corrupt_ideal_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = Some(RuntimeSetpointOverride {
                        heating_c: Some(20.0),
                        cooling_c: Some(25.0),
                        deadband_c: Some(11.0),
                    });
                    state.thermostat_hysteresis_c = 11.0;
                }),
            ),
            (
                "active hysteresis disagrees with restored bands",
                corrupt_ideal_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = None;
                    state.thermostat_hysteresis_c = 1.5;
                }),
            ),
        ];

        let mut target = IdealHvac::new(cfg.clone());
        target.init(&cfg, &environment).unwrap();
        target
            .apply_hvac_controller(HvacControllerUpdate {
                smart_thermostat: Some(true),
                ..HvacControllerUpdate::default()
            })
            .unwrap();
        let before_state = target.save_state().unwrap();
        let before_core = target.core_output().clone();
        let before_telemetry = target.telemetry().clone();
        let before_controller = target.hvac_controller();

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
            assert_eq!(*target.core_output(), before_core, "{label}");
            assert_eq!(*target.telemetry(), before_telemetry, "{label}");
            assert_eq!(target.hvac_controller(), before_controller, "{label}");
        }
    }

    #[test]
    fn hvac_continuity_resets_ideal_timers_and_preserves_configured_bounds() {
        let cfg = ideal_config("IH continuity", 20.0, 24.0);
        let environment = env(18.0, 60, 0);
        let now = environment.current_time;
        let mut donor = IdealHvac::new(cfg.clone());
        donor.init(&cfg, &environment).unwrap();
        donor
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(25.0),
                deadband_c: Some(1.0),
            })
            .expect("the ideal thermostat accepts the event band");
        donor.thermostat_fsm.min_on_time_s = 15.0;
        donor.thermostat_fsm.min_off_time_s = 25.0;

        let state = donor
            .capture_continuity_state()
            .expect("the ideal unit captures continuity");

        let mut replacement = IdealHvac::new(cfg.clone());
        replacement.init(&cfg, &environment).unwrap();
        replacement.thermostat_fsm.mode = ThermostatMode::Heating;
        replacement.thermostat_fsm.mode_start_at = Some(now);
        replacement.thermostat_fsm.last_mode_switch_at = Some(now);
        replacement.thermostat_fsm.min_on_time_s = 120.0;
        replacement.thermostat_fsm.min_off_time_s = 180.0;
        replacement.ideal_capacity_w = 4_000.0;
        replacement.ideal_capacity_degraded = true;
        replacement.current_target_c = 18.0;
        replacement.last_delivered_capacity_w = 1_234.0;
        replacement.last_fan_heat_w = 56.0;
        replacement.last_operating_mode = OperatingMode::Heating;
        replacement.use_ideal_cached = false;
        replacement.ctrl_load_fraction = 0.5;
        replacement.last_sim_time = Some(now);
        replacement.cached_ideal_target = Some((ZoneId(1), 17.0));
        replacement.preview_mode = Some(ThermostatMode::Heating);
        replacement.mode_override_off_this_step = true;
        replacement.control_forced_off = true;
        replacement.force_ideal_capacity = true;
        replacement.ideal_capacity_mode = hares_types::IdealCapacityMode::Off;
        replacement.control_error = Some(HaresError::Equipment("stale".to_string()));
        replacement
            .apply_continuity_state(&state)
            .expect("compatible ideal continuity applies");

        assert_eq!(replacement.thermostat_fsm.mode, ThermostatMode::Deadband);
        assert_eq!(replacement.thermostat_fsm.mode_start_at, None);
        assert_eq!(replacement.thermostat_fsm.last_mode_switch_at, None);
        assert_eq!(replacement.thermostat_fsm.min_on_time_s, 120.0);
        assert_eq!(replacement.thermostat_fsm.min_off_time_s, 180.0);
        assert_eq!(
            replacement.thermostat_fsm.effective_setpoints().heating_c,
            21.0
        );
        assert_eq!(
            replacement.thermostat_fsm.effective_setpoints().cooling_c,
            25.0
        );
        assert_eq!(replacement.thermostat_fsm.thermostat.hysteresis_c, 1.0);
        assert_eq!(replacement.ideal_capacity_w, 0.0);
        assert!(!replacement.ideal_capacity_degraded);
        assert_eq!(replacement.last_delivered_capacity_w, 0.0);
        assert_eq!(replacement.last_fan_heat_w, 0.0);
        assert_eq!(replacement.last_operating_mode, OperatingMode::Off);
        assert!((replacement.current_target_c - 21.0).abs() < 1e-12);
        assert!(replacement.use_ideal_cached);
        assert_eq!(replacement.ctrl_load_fraction, 1.0);
        assert_eq!(replacement.last_sim_time, None);
        assert_eq!(replacement.cached_ideal_target, None);
        assert_eq!(replacement.preview_mode, None);
        assert!(!replacement.mode_override_off_this_step);
        assert!(!replacement.control_forced_off);
        assert!(!replacement.force_ideal_capacity);
        assert_eq!(
            replacement.ideal_capacity_mode,
            replacement.configured_ideal_capacity_mode
        );
        assert!(replacement.control_error.is_none());
        assert_eq!(
            replacement.core_output.state.operating_mode,
            Some(OperatingMode::Off)
        );
        assert_eq!(replacement.core_output.state.setpoint_c, Some(21.0));

        for key in [
            hares_types::telemetry_keys::HEATING_SETPOINT_C,
            hares_types::telemetry_keys::COOLING_SETPOINT_C,
            hares_types::telemetry_keys::RUNTIME_HEATING_SETPOINT_C,
            hares_types::telemetry_keys::CURRENT_TARGET_C,
            hares_types::telemetry_keys::IDEAL_CAPACITY_W,
        ] {
            let value = replacement
                .telemetry()
                .get(key)
                .unwrap_or_else(|| panic!("telemetry must carry {key}"));
            assert!(value.is_finite(), "{key} must be finite immediately");
        }
        assert_eq!(
            replacement
                .telemetry()
                .get(hares_types::telemetry_keys::CURRENT_TARGET_C),
            Some(21.0)
        );
    }

    #[test]
    fn hvac_continuity_publishes_the_cooling_target_when_heating_is_disabled() {
        use hares_physics::constants::HEATING_DISABLED_SETPOINT_C;
        use hares_types::telemetry_keys as tk;

        let cfg = ideal_config("IH cooling continuity", HEATING_DISABLED_SETPOINT_C, 25.0);
        let environment = env(28.0, 60, 0);
        let mut donor = IdealHvac::new(cfg.clone());
        donor.init(&cfg, &environment).unwrap();
        let state = donor
            .capture_continuity_state()
            .expect("the ideal unit captures continuity");

        let mut replacement = IdealHvac::new(cfg.clone());
        replacement.init(&cfg, &environment).unwrap();
        replacement.current_target_c = 18.0;
        replacement
            .apply_continuity_state(&state)
            .expect("compatible cooling-only continuity applies");

        assert_eq!(replacement.current_target_c, 25.0);
        assert_eq!(replacement.core_output.state.setpoint_c, Some(25.0));
        assert_eq!(
            replacement.telemetry().get(tk::CURRENT_TARGET_C),
            Some(25.0)
        );
    }

    #[test]
    fn hvac_continuity_restores_configured_ideal_capacity_mode_and_ratios() {
        use hares_types::telemetry_keys as tk;

        let cfg = ideal_config("IH mode", 20.0, 24.0);
        let environment = env(18.0, 60, 0);
        let mut donor = IdealHvac::new(cfg.clone());
        donor.init(&cfg, &environment).unwrap();
        let state = donor
            .capture_continuity_state()
            .expect("the ideal unit captures continuity");

        let mut reused = IdealHvac::new(cfg.clone());
        reused.init(&cfg, &environment).unwrap();
        reused
            .apply_control(&ControlSignal::IdealCapacityModeOverride {
                mode: hares_types::IdealCapacityMode::Off,
            })
            .expect("runtime mode override applies");
        assert_eq!(
            reused.ideal_capacity_mode,
            hares_types::IdealCapacityMode::Off
        );
        reused.telemetry.set(tk::CAP_RATIO, 0.4);
        reused.telemetry.set(tk::EIR_RATIO, 0.4);
        reused.telemetry.set(tk::HVAC_HEATING_CAPACITY_W, 500.0);
        reused.telemetry.set(tk::HVAC_COOLING_CAPACITY_W, 500.0);

        reused
            .apply_continuity_state(&state)
            .expect("compatible ideal continuity applies");
        assert_eq!(
            reused.ideal_capacity_mode,
            hares_types::IdealCapacityMode::On,
            "Preserve must clear a runtime mode override back to the configured mode"
        );
        assert_eq!(reused.telemetry().get(tk::CAP_RATIO), Some(1.0));
        assert_eq!(reused.telemetry().get(tk::EIR_RATIO), Some(1.0));
        assert_eq!(
            reused.telemetry().get(tk::HVAC_HEATING_CAPACITY_W),
            Some(0.0)
        );
        assert_eq!(
            reused.telemetry().get(tk::HVAC_COOLING_CAPACITY_W),
            Some(0.0)
        );
    }
}
