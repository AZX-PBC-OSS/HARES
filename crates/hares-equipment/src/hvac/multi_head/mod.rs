//! Composite multi-head mini-split / VRF equipment model.
//!
//! One `MultiHeadMiniSplit` owns a shared variable-speed outdoor condenser and
//! `N >= 2` indoor heads bound to distinct conditioned zones. Heads are sorted
//! canonically by `(ZoneId, head_id)` once at construction; every calculation,
//! port deposit, telemetry write, residual attribution and checkpoint uses
//! that order.

pub mod allocation;
pub mod checkpoint;
pub mod config;
pub mod controls;
pub mod physics;
pub mod stage_table;
mod step;
pub mod telemetry;

use std::borrow::Cow;
use std::time::Duration;

use crate::config::constructor_equipment_id;
use crate::hvac::coil_physics::coil_ao_factor;
use crate::hvac::heat_pump::defrost::{
    DefrostCycleTracker, DefrostInputs, DefrostPowerModel, evaluate_defrost_weather_for_model,
};
use crate::hvac::helpers::lookup_zone;
use crate::hvac::reactive::{FAN_MOTOR_ZIP, secondary_motor_real_multiplier, secondary_motor_zip};
use crate::hvac::thermostat::{
    RuntimeSetpointOverride, ThermalSetpoints, ThermostatFsm, ThermostatMode,
};
use crate::{
    Equipment, EquipmentConfig, EquipmentRegistry, ThermostatSetpointState, load_versioned,
    try_save_versioned,
};
use hares_physics::constants::{COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C};
use hares_physics::psychrometrics::{humidity_ratio_from_twb, zone_wet_bulb_c};
use hares_physics::zip::PowerFactorCache;
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentHealthCounts, EquipmentId, ExecutionStage, FuelType, HaresError,
    HvacControllerMetadata, HvacControllerUpdate, IdealZoneCapacity, OperatingMode,
    PortContribution, PortDeclaration, PortSlots, ResolvedHvacController, ScheduleSource,
    ScheduleSourceState, Telemetry, ThermalCategory, ThermostatAxes, ThermostatAxis,
    ThermostatBandClass, Warning, ZoneId, demand_response_command,
};

use self::allocation::allocate_in_place;
use self::checkpoint::{HeadCheckpointState, MultiHeadCheckpointState, OutdoorCheckpointState};
use self::config::{DEFAULT_MIN_PLR, MULTI_HEAD_MINI_SPLIT_TYPE_NAME};
pub use self::config::{HeadConfig, MULTI_HEAD_MSHP_CHECKPOINT_VERSION, MultiHeadMiniSplitConfig};
use self::controls::{ModeDecision, OutdoorMode, apply_reversal_lock, arbitrate_mode_with};
use self::physics::{
    EffectiveDefrost, OutdoorEval, OutdoorEvalInput, ResolvedOutdoorAxis,
    attribute_shared_component, compose_effective_defrost, cooling_coil_capacity_w,
    crankcase_power_w, evaluate_outdoor, heating_coil_capacity_w, linear_fan_power_w,
    pan_heater_power_w, resolve_outdoor_axis,
};
use self::telemetry::{
    HeadTelemetryKeys, MultiHeadTelemetryCaches, all_telemetry_fields_for_stage_count,
    build_head_telemetry_keys, system_telemetry_fields,
};

pub use config::{
    CapacityAllocationPolicy, CombinationRatioCurveConfig, CondenserType, ModePriority,
    MultispeedOutdoorAxisConfig, OutdoorPerformanceModel, VrfSysCurveAxisConfig,
    defrost_default_vrf,
};
pub use stage_table::{
    MultiHeadHeadSummary, MultiHeadOutdoorAxisSummary, MultiHeadOutdoorModelKind,
    MultiHeadStageTable, MultiHeadVrfCurveSummary, axis_summary,
};

use hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;

/// AHRI rated indoor dry-bulb [C] for head coil Ao calibration.
const AHRI_RATED_INDOOR_DB_C: f64 = 26.666_666_666_7;
/// AHRI rated indoor wet-bulb [C] for head coil Ao calibration.
const AHRI_RATED_INDOOR_WB_C: f64 = 19.444_444_444_4;
/// Standard rated pressure [kPa] for head coil Ao calibration.
const RATED_PRESSURE_KPA: f64 = 101.3;

/// Declared dual-mode end uses, static so the trait accessor never allocates.
static DECLARED_DUAL_END_USES: [EndUse; 2] = [EndUse::HVAC_HEATING, EndUse::HVAC_COOLING];

/// Per-head runtime state.
struct HeadRuntime {
    config: HeadConfig,
    zone: ZoneId,
    ao: f64,
    rated_airflow_m3_s: f64,
    thermostat: ThermostatFsm,
    mode_override: Option<OperatingMode>,
    // Last committed delivery and telemetry values.
    last_shr: Option<f64>,
    last_adp_c: f64,
    last_bypass_factor: f64,
    last_delivery_q_w: f64,
    last_thermal_output_w: f64,
    last_sensible_cooling_w: f64,
    last_coil_sensible_cooling_w: f64,
    last_latent_cooling_w: f64,
    last_electric_w: f64,
    last_reactive_var: f64,
    last_unmet_heating_w: f64,
    last_unmet_cooling_w: f64,
    last_fan_w: f64,
    last_called_axis: Option<ThermostatAxis>,
    // Transient step-local request from IdealCapacityForZone.
    pending_ideal: Option<(f64, bool)>,
}

#[derive(Clone, Copy, Debug, Default)]
struct HeadStepResult {
    shr: Option<f64>,
    adp_c: f64,
    bypass_factor: f64,
    delivery_q_w: f64,
    thermal_output_w: f64,
    sensible_cooling_mag_w: f64,
    latent_cooling_mag_w: f64,
    fan_w_raw: f64,
    unmet_heating_w: f64,
    unmet_cooling_w: f64,
    port_sensible_gain_w: f64,
    port_latent_gain_w: f64,
    moisture_mass_flow_kg_s: f64,
    cooling_deposit: bool,
}

/// Pre-allocated scratch buffers reused across control passes and steps.
#[derive(Default)]
struct CondenserStepScratch {
    heating_demands: Vec<f64>,
    cooling_demands: Vec<f64>,
    q_caps: Vec<f64>,
    q_max: Vec<f64>,
    q_del: Vec<f64>,
    results: Vec<HeadStepResult>,
    fractions: Vec<f64>,
    sorted_order: Vec<usize>,
    priorities: Vec<Option<u32>>,
    zones: Vec<ZoneId>,
    weights_act: Vec<f64>,
    weights_standby: Vec<f64>,
    p_act: Vec<f64>,
    p_amb: Vec<f64>,
    q_act: Vec<f64>,
    q_amb: Vec<f64>,
    fan_attrib: Vec<f64>,
    q_fan: Vec<f64>,
    head_p: Vec<f64>,
    head_q: Vec<f64>,
    space_fractions: Vec<f64>,
    active_targets: Vec<Option<crate::IdealTarget>>,
}

impl CondenserStepScratch {
    fn for_heads(n: usize) -> Self {
        Self {
            heating_demands: vec![0.0; n],
            cooling_demands: vec![0.0; n],
            q_caps: vec![0.0; n],
            q_max: vec![0.0; n],
            q_del: vec![0.0; n],
            results: vec![HeadStepResult::default(); n],
            fractions: vec![0.0; n],
            sorted_order: (0..n).collect(),
            priorities: vec![None; n],
            zones: vec![ZoneId(0); n],
            weights_act: vec![0.0; n],
            weights_standby: vec![0.0; n],
            p_act: vec![0.0; n],
            p_amb: vec![0.0; n],
            q_act: vec![0.0; n],
            q_amb: vec![0.0; n],
            fan_attrib: vec![0.0; n],
            q_fan: vec![0.0; n],
            head_p: vec![0.0; n],
            head_q: vec![0.0; n],
            space_fractions: vec![1.0; n],
            active_targets: vec![None; n],
        }
    }

    fn reset(&mut self) {
        self.heating_demands.fill(0.0);
        self.cooling_demands.fill(0.0);
        self.q_caps.fill(0.0);
        self.q_max.fill(0.0);
        self.q_del.fill(0.0);
        self.results.fill(HeadStepResult::default());
        self.fractions.fill(0.0);
        self.weights_act.fill(0.0);
        self.weights_standby.fill(0.0);
        self.p_act.fill(0.0);
        self.p_amb.fill(0.0);
        self.q_act.fill(0.0);
        self.q_amb.fill(0.0);
        self.fan_attrib.fill(0.0);
        self.q_fan.fill(0.0);
        self.head_p.fill(0.0);
        self.head_q.fill(0.0);
    }
}

/// Composite multi-head mini-split / VRF equipment.
pub struct MultiHeadMiniSplit {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    telemetry_caches: MultiHeadTelemetryCaches,
    head_telemetry_keys: Vec<HeadTelemetryKeys>,
    core_output: CoreOutput,
    config: MultiHeadMiniSplitConfig,
    heads: Vec<HeadRuntime>,
    canonical_zone_ids: Vec<ZoneId>,
    head_ids: Vec<String>,
    cooling_axis: ResolvedOutdoorAxis,
    heating_axis: ResolvedOutdoorAxis,
    master_head_index: Option<usize>,
    controller: HvacControllerMetadata,
    zip: hares_physics::zip::ResolvedZip,
    fan_zip: hares_physics::zip::ZipLoad,
    zip_pf_cache: PowerFactorCache,
    fan_zip_pf_cache: PowerFactorCache,
    warnings: Vec<Warning>,
    // Outdoor runtime state.
    active_mode: OutdoorMode,
    last_non_off_mode: Option<OutdoorMode>,
    elapsed_since_reversal_s: f64,
    pan_heater_on: bool,
    defrost_tracker: DefrostCycleTracker,
    ctrl_duty_cycle: f64,
    ctrl_load_fraction: f64,
    ctrl_power_limit_w: Option<f64>,
    ctrl_mode_override: Option<OperatingMode>,
    dr_level: DRLevel,
    dr_load_fraction: f64,
    dr_duty_cycle: f64,
    dr_duration_remaining_s: Option<f64>,
    max_capacity_fraction: f64,
    // Last committed published values.
    last_operating_mode: OperatingMode,
    last_electric_w: f64,
    last_reactive_var: f64,
    last_thermal_output_w: Option<f64>,
    last_sensible_cooling_w: Option<f64>,
    last_latent_cooling_w: Option<f64>,
    last_cop: Option<f64>,
    last_main_power_w: Option<f64>,
    last_electric_heating_w: f64,
    last_electric_cooling_w: f64,
    last_nominal_draw_w: Option<f64>,
    last_speed_index: u8,
    last_plr: f64,
    last_plf: f64,
    last_rtf: f64,
    last_defrost_active: bool,
    last_crankcase_w: f64,
    last_pan_heater_w: f64,
    // Transient.
    control_error: Option<HaresError>,
    scratch: CondenserStepScratch,
    initialized: bool,
}

impl MultiHeadMiniSplit {
    /// Construct the composite model. Validation runs at [`Equipment::init`];
    /// `new` keeps the descriptor usable for registry introspection even from a
    /// raw default payload.
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let equipment_id = constructor_equipment_id(&config);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(equipment_id),
            name: config.name.clone(),
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed(MULTI_HEAD_MINI_SPLIT_TYPE_NAME),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Thermal,
            control_capabilities: ControlCapabilities::ZONE_SCOPED_CONTROL
                | ControlCapabilities::IDEAL_CAPACITY
                | ControlCapabilities::THERMAL_SETPOINT
                | ControlCapabilities::THERMAL_SETPOINT_DELTA
                | ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::DUTY_CYCLE
                | ControlCapabilities::LOAD_FRACTION
                | ControlCapabilities::POWER_LIMIT
                | ControlCapabilities::DEMAND_RESPONSE
                | ControlCapabilities::MAX_CAPACITY_FRACTION
                | ControlCapabilities::NON_HVAC_ZONE_INPUT,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_MODE
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_SPEED
                | CoreCapabilities::HAS_COP,
            telemetry_fields: system_telemetry_fields(),
            zone_type: None,
        };
        let system = system_telemetry_fields();
        let telemetry = Telemetry::from_fields(&system);
        Self {
            descriptor,
            ports: vec![PortDeclaration::electrical()],
            telemetry,
            telemetry_caches: MultiHeadTelemetryCaches::default(),
            head_telemetry_keys: Vec::new(),
            core_output: CoreOutput::default(),
            config: MultiHeadMiniSplitConfig {
                equipment_id: None,
                heads: Vec::new(),
                cooling: OutdoorPerformanceModel::VrfSysCurve(VrfSysCurveAxisConfig {
                    rated_capacity_w: 1.0,
                    rated_eir: 1.0,
                    cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    outdoor_temp_boundary_c: None,
                    cap_ft_high: None,
                    eir_ft_high: None,
                    eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
                    eir_fplr_high: None,
                    plf_fplr: [0.85, 0.15, 0.0],
                    min_plr: DEFAULT_MIN_PLR,
                }),
                heating: OutdoorPerformanceModel::VrfSysCurve(VrfSysCurveAxisConfig {
                    rated_capacity_w: 1.0,
                    rated_eir: 1.0,
                    cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    outdoor_temp_boundary_c: None,
                    cap_ft_high: None,
                    eir_ft_high: None,
                    eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
                    eir_fplr_high: None,
                    plf_fplr: [0.85, 0.15, 0.0],
                    min_plr: DEFAULT_MIN_PLR,
                }),
                piping_correction_factor_cooling: 1.0,
                piping_correction_factor_heating: 1.0,
                mode_priority: ModePriority::LoadPriority,
                min_mode_switch_time_s: config::DEFAULT_MIN_MODE_SWITCH_TIME_S,
                capacity_allocation_policy: CapacityAllocationPolicy::WaterFilling,
                defrost: config::defrost_default_vrf(),
                crankcase_heater_w: config::DEFAULT_CRANKCASE_HEATER_W,
                crankcase_max_temp_c: config::DEFAULT_CRANKCASE_MAX_TEMP_C,
                crankcase_capacity_curve_coeffs: None,
                pan_heater_w: config::DEFAULT_PAN_HEATER_W,
                pan_heater_temp_c: config::DEFAULT_PAN_HEATER_TEMP_C,
                design_combination_ratio: config::DEFAULT_DESIGN_COMBINATION_RATIO,
                cr_curve_cooling: None,
                cr_curve_heating: None,
                min_oat_compressor_cooling_c: None,
                max_oat_heating_c: None,
                num_compressors: 1,
                heat_recovery: false,
                condenser_type: CondenserType::AirCooled,
                integrated_electric_backup: false,
                continuous_fan: false,
                autosize_heating: false,
                autosize_cooling: false,
            },
            heads: Vec::new(),
            canonical_zone_ids: Vec::new(),
            head_ids: Vec::new(),
            cooling_axis: ResolvedOutdoorAxis {
                model: physics::ResolvedOutdoorModel::Vrf(physics::ResolvedVrf {
                    rated_capacity_w: 1.0,
                    rated_eir: 1.0,
                    cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    outdoor_temp_boundary_c: None,
                    cap_ft_high: None,
                    eir_ft_high: None,
                    eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
                    eir_fplr_high: None,
                    plf_fplr: [0.85, 0.15, 0.0],
                    min_plr: DEFAULT_MIN_PLR,
                }),
                cr: 1.0,
                f_cr: 1.0,
                piping_correction_factor: 1.0,
            },
            heating_axis: ResolvedOutdoorAxis {
                model: physics::ResolvedOutdoorModel::Vrf(physics::ResolvedVrf {
                    rated_capacity_w: 1.0,
                    rated_eir: 1.0,
                    cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    outdoor_temp_boundary_c: None,
                    cap_ft_high: None,
                    eir_ft_high: None,
                    eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
                    eir_fplr_high: None,
                    plf_fplr: [0.85, 0.15, 0.0],
                    min_plr: DEFAULT_MIN_PLR,
                }),
                cr: 1.0,
                f_cr: 1.0,
                piping_correction_factor: 1.0,
            },
            master_head_index: None,
            controller: HvacControllerMetadata::default(),
            zip: hares_physics::zip::ResolvedZip::governing(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            fan_zip: FAN_MOTOR_ZIP,
            zip_pf_cache: PowerFactorCache::new(0.0),
            fan_zip_pf_cache: PowerFactorCache::new(FAN_MOTOR_ZIP.pf),
            warnings: Vec::new(),
            active_mode: OutdoorMode::Off,
            last_non_off_mode: None,
            elapsed_since_reversal_s: 0.0,
            pan_heater_on: false,
            defrost_tracker: DefrostCycleTracker::new(),
            ctrl_duty_cycle: 1.0,
            ctrl_load_fraction: 1.0,
            ctrl_power_limit_w: None,
            ctrl_mode_override: None,
            dr_level: DRLevel::Normal,
            dr_load_fraction: 1.0,
            dr_duty_cycle: 1.0,
            dr_duration_remaining_s: None,
            max_capacity_fraction: 1.0,
            last_operating_mode: OperatingMode::Off,
            last_electric_w: 0.0,
            last_reactive_var: 0.0,
            last_thermal_output_w: Some(0.0),
            last_sensible_cooling_w: Some(0.0),
            last_latent_cooling_w: Some(0.0),
            last_cop: None,
            last_main_power_w: Some(0.0),
            last_electric_heating_w: 0.0,
            last_electric_cooling_w: 0.0,
            last_nominal_draw_w: None,
            last_speed_index: 0,
            last_plr: 0.0,
            last_plf: 1.0,
            last_rtf: 0.0,
            last_defrost_active: false,
            last_crankcase_w: 0.0,
            last_pan_heater_w: 0.0,
            control_error: None,
            scratch: CondenserStepScratch::for_heads(0),
            initialized: false,
        }
    }

    /// Access the configuration this instance initialized with.
    #[must_use]
    pub fn config(&self) -> &MultiHeadMiniSplitConfig {
        &self.config
    }

    /// Resolved stage/curve summary for this instance.
    #[must_use]
    pub fn stage_table(&self) -> MultiHeadStageTable {
        stage_table::MultiHeadStageTable::from_config(&self.config)
    }

    fn head_index_for_zone(&self, zone: ZoneId) -> Option<usize> {
        self.canonical_zone_ids
            .iter()
            .position(|candidate| *candidate == zone)
    }

    fn electrical_bus_id(&self) -> hares_types::BusId {
        self.ports
            .iter()
            .find(|decl| decl.port_type == hares_types::PortType::Electrical)
            .and_then(|decl| decl.electrical_bus_id)
            .unwrap_or(hares_types::BusId::MAIN)
    }

    fn supports_remote_dr(&self) -> bool {
        self.descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE)
    }

    fn resolved_controller(&self) -> ResolvedHvacController {
        ResolvedHvacController::new(
            self.controller,
            self.heads
                .first()
                .map_or(1.0, |head| head.thermostat.configured_hysteresis_c()),
        )
    }

    /// Whether a validated controller update changes the composite's metadata
    /// or any head's configured switching band.
    fn controller_update_changes(
        &self,
        update: HvacControllerUpdate,
        candidate: ResolvedHvacController,
    ) -> bool {
        candidate.metadata() != self.controller
            || (update.deadband_precision_c.is_some()
                && self.heads.iter().any(|head| {
                    head.thermostat.configured_hysteresis_c() != candidate.deadband_precision_c()
                }))
    }

    fn wrap_head_error(&self, head_context: &str, err: HaresError) -> HaresError {
        let owner = format!("Multi Head Mini Split '{}'", self.descriptor.name);
        match err {
            HaresError::Control(message) => {
                HaresError::Control(format!("{owner}: {head_context}: {message}"))
            }
            HaresError::Equipment(message) => {
                HaresError::Equipment(format!("{owner}: {head_context}: {message}"))
            }
            HaresError::ThermostatBand {
                field,
                value_c,
                class,
            } => HaresError::ThermostatBand {
                field: format!("{owner}: {head_context}: {field}"),
                value_c,
                class,
            },
            other => other,
        }
    }

    /// Re-label the composite for end-use routing (`ByEndUse` dispatch) by its
    /// outdoor mode; `Off` keeps the previous label.
    fn route_end_use_by_outdoor_mode(&mut self, mode: OutdoorMode) {
        match mode {
            OutdoorMode::Heating => self.descriptor.end_use = EndUse::HVAC_HEATING,
            OutdoorMode::Cooling => self.descriptor.end_use = EndUse::HVAC_COOLING,
            OutdoorMode::Off => {}
        }
    }

    /// Label the composite for end-use routing from the gathered active
    /// targets. `exact_pending` commits from the exact `pending_ideal`
    /// magnitudes the step's Stage 3 uses when every active target has one;
    /// otherwise (and always for the pre-dispatch preview) the unambiguous
    /// indicator rule applies and a simultaneous mixed-axis `LoadPriority`
    /// call preserves the previous label until commit or Stage 9.
    fn route_control_end_use(
        &mut self,
        env: &EnvironmentState,
        targets: &[Option<crate::IdealTarget>],
        exact_pending: bool,
    ) {
        let mut heat_calls = false;
        let mut cool_calls = false;
        for target in targets.iter().flatten() {
            match target.axis {
                ThermostatAxis::Heating => heat_calls = true,
                ThermostatAxis::Cooling => cool_calls = true,
            }
        }
        let ambiguous_load_priority = self.config.mode_priority == ModePriority::LoadPriority
            && self.ctrl_mode_override.is_none()
            && heat_calls
            && cool_calls;
        if exact_pending
            && targets.iter().enumerate().all(|(idx, target)| {
                target.is_none()
                    || self.heads[idx]
                        .pending_ideal
                        .is_some_and(|(capacity_w, _)| capacity_w.is_finite())
            })
        {
            let decision = self.resolve_outdoor_mode_decision_with(
                env,
                |idx| match targets[idx] {
                    Some(_) => self.heads[idx]
                        .pending_ideal
                        .map_or(0.0, |(capacity_w, _)| capacity_w.max(0.0)),
                    None => 0.0,
                },
                |idx| match targets[idx] {
                    Some(_) => self.heads[idx]
                        .pending_ideal
                        .map_or(0.0, |(capacity_w, _)| (-capacity_w).max(0.0)),
                    None => 0.0,
                },
            );
            self.route_end_use_by_outdoor_mode(decision.mode);
            return;
        }
        if ambiguous_load_priority {
            return;
        }
        let decision = self.resolve_outdoor_mode_decision_with(
            env,
            |idx| {
                targets[idx].map_or(0.0, |target| match target.axis {
                    ThermostatAxis::Heating => 1.0,
                    ThermostatAxis::Cooling => 0.0,
                })
            },
            |idx| {
                targets[idx].map_or(0.0, |target| match target.axis {
                    ThermostatAxis::Cooling => 1.0,
                    ThermostatAxis::Heating => 0.0,
                })
            },
        );
        self.route_end_use_by_outdoor_mode(decision.mode);
    }

    /// Resolve the outdoor mode for one step from per-head heating/cooling
    /// demand sources: arbitration, global override, every forced-Off gate,
    /// unavailable periods, and the reversal lock. Shared by preview/commit
    /// control and the step's mode selection so they can never diverge.
    fn resolve_outdoor_mode_decision_with<H, C>(
        &self,
        env: &EnvironmentState,
        heating_at: H,
        cooling_at: C,
    ) -> ModeDecision
    where
        H: Fn(usize) -> f64,
        C: Fn(usize) -> f64,
    {
        let n = self.heads.len();
        let bus_ok = env.grid.bus_energized(self.electrical_bus_id());
        let effective_load = (self.ctrl_duty_cycle
            * self.ctrl_load_fraction
            * self.dr_duty_cycle
            * self.dr_load_fraction)
            .clamp(0.0, 1.0);
        let f_max = self.max_capacity_fraction.clamp(0.0, 1.0);
        let power_limit_active = self.ctrl_power_limit_w.is_some_and(|limit| limit <= 0.0);
        let override_mode = self.ctrl_mode_override.map(OutdoorMode::from_override);
        let desired_from_arbitration = arbitrate_mode_with(
            &self.config.mode_priority,
            self.master_head_index,
            n,
            |index| (heating_at(index), cooling_at(index)),
        );
        let mut desired = override_mode.unwrap_or(desired_from_arbitration);
        if override_mode == Some(OutdoorMode::Off)
            || !bus_ok
            || effective_load <= 0.0
            || f_max <= 0.0
            || power_limit_active
            || self
                .heads
                .iter()
                .all(|head| head.mode_override == Some(OperatingMode::Off))
        {
            desired = OutdoorMode::Off;
        }
        if desired == OutdoorMode::Heating && env.unavailable_periods.zeroes_space_heating() {
            desired = OutdoorMode::Off;
        }
        if desired == OutdoorMode::Cooling && env.unavailable_periods.zeroes_space_cooling() {
            desired = OutdoorMode::Off;
        }
        let last_mode_has_demand = match self.last_non_off_mode {
            Some(OutdoorMode::Heating) => (0..n).any(|index| heating_at(index) > 0.0),
            Some(OutdoorMode::Cooling) => (0..n).any(|index| cooling_at(index) > 0.0),
            _ => false,
        };
        apply_reversal_lock(
            desired,
            self.active_mode,
            self.last_non_off_mode,
            self.elapsed_since_reversal_s,
            self.config.min_mode_switch_time_s,
            last_mode_has_demand,
        )
    }

    fn apply_dr_level(&mut self, level: DRLevel) {
        self.dr_level = level;
        match level {
            DRLevel::Normal => {
                self.dr_load_fraction = 1.0;
                self.dr_duty_cycle = 1.0;
            }
            DRLevel::Moderate => {
                self.dr_load_fraction = 1.0;
                self.dr_duty_cycle = 1.0;
            }
            DRLevel::High => {
                self.dr_load_fraction = 0.8;
                self.dr_duty_cycle = 1.0;
            }
            DRLevel::Critical => {
                self.dr_load_fraction = 0.5;
                self.dr_duty_cycle = 1.0;
            }
            DRLevel::GridEmergency => {
                self.dr_load_fraction = 0.0;
                self.dr_duty_cycle = 1.0;
            }
        }
    }

    fn dr_heating_offset_c(&self) -> f64 {
        match self.dr_level {
            DRLevel::Moderate => -1.0,
            DRLevel::High => -2.0,
            DRLevel::Critical => -3.0,
            DRLevel::Normal | DRLevel::GridEmergency => 0.0,
        }
    }

    fn dr_cooling_offset_c(&self) -> f64 {
        match self.dr_level {
            DRLevel::Moderate => 1.0,
            DRLevel::High => 2.0,
            DRLevel::Critical => 3.0,
            DRLevel::Normal | DRLevel::GridEmergency => 0.0,
        }
    }

    fn dr_runtime_override(&self, idx: usize) -> Option<RuntimeSetpointOverride> {
        if !matches!(
            self.dr_level,
            DRLevel::Moderate | DRLevel::High | DRLevel::Critical
        ) {
            return None;
        }
        let fsm = &self.heads[idx].thermostat;
        let scheduled = fsm
            .static_setpoints
            .with_schedule_override(fsm.schedule_setpoints);
        let explicit = fsm.runtime_setpoints;
        let heating_base = explicit
            .and_then(|runtime| runtime.heating_c)
            .unwrap_or(scheduled.heating_c);
        let cooling_base = explicit
            .and_then(|runtime| runtime.cooling_c)
            .unwrap_or(scheduled.cooling_c);
        Some(RuntimeSetpointOverride {
            heating_c: Some(if heating_base == HEATING_DISABLED_SETPOINT_C {
                heating_base
            } else {
                heating_base + self.dr_heating_offset_c()
            }),
            cooling_c: Some(if cooling_base == COOLING_DISABLED_SETPOINT_C {
                cooling_base
            } else {
                cooling_base + self.dr_cooling_offset_c()
            }),
            deadband_c: explicit.and_then(|runtime| runtime.deadband_c),
        })
    }

    fn control_setpoints(&self, idx: usize) -> ThermalSetpoints {
        let fsm = &self.heads[idx].thermostat;
        if let Some(runtime) = self.dr_runtime_override(idx) {
            fsm.static_setpoints
                .with_schedule_override(fsm.schedule_setpoints)
                .with_control_override(Some(runtime))
        } else {
            fsm.effective_setpoints()
        }
    }

    fn effective_globe_gates(&self, env: &EnvironmentState, axis: ThermostatAxis) -> bool {
        let target_unavailable = match axis {
            ThermostatAxis::Heating => env.unavailable_periods.zeroes_space_heating(),
            ThermostatAxis::Cooling => env.unavailable_periods.zeroes_space_cooling(),
        };
        env.grid.bus_energized(self.electrical_bus_id())
            && !target_unavailable
            && self.ctrl_mode_override != Some(OperatingMode::Off)
            && self.ctrl_duty_cycle > 0.0
            && self.ctrl_load_fraction > 0.0
            && self.dr_duty_cycle > 0.0
            && self.dr_load_fraction > 0.0
            && self.max_capacity_fraction > 0.0
            && self.ctrl_power_limit_w.is_none_or(|limit| limit > 0.0)
    }

    fn head_call_target(
        &self,
        env: &EnvironmentState,
        idx: usize,
        preview_mode: Option<ThermostatMode>,
    ) -> Option<crate::IdealTarget> {
        let head = &self.heads[idx];
        let setpoints = self.control_setpoints(idx);
        let forced = if let Some(mode) = self.ctrl_mode_override {
            Some(OutdoorMode::from_override(mode))
        } else {
            head.mode_override.map(OutdoorMode::from_override)
        };
        let axis = if let Some(mode) = forced {
            match mode {
                OutdoorMode::Off => return None,
                OutdoorMode::Heating => ThermostatAxis::Heating,
                OutdoorMode::Cooling => ThermostatAxis::Cooling,
            }
        } else {
            match preview_mode? {
                ThermostatMode::Heating => ThermostatAxis::Heating,
                ThermostatMode::Cooling => ThermostatAxis::Cooling,
                ThermostatMode::Deadband => return None,
            }
        };
        if !self.effective_globe_gates(env, axis) {
            return None;
        }
        let oat = env.weather.outdoor_temp_c;
        let target_c = match axis {
            ThermostatAxis::Heating => {
                if self.config.max_oat_heating_c.is_some_and(|max| oat > max) {
                    return None;
                }
                setpoints.heating_c
            }
            ThermostatAxis::Cooling => {
                if self
                    .config
                    .min_oat_compressor_cooling_c
                    .is_some_and(|min| oat < min)
                {
                    return None;
                }
                setpoints.cooling_c
            }
        };
        if !target_c.is_finite() {
            return None;
        }
        Some(crate::IdealTarget {
            zone: head.zone,
            target_c,
            axis,
        })
    }

    fn compute_preview_targets(&mut self, env: &EnvironmentState) {
        self.control_error = None;
        let mut targets = std::mem::take(&mut self.scratch.active_targets);
        for target in targets.iter_mut() {
            *target = None;
        }
        for (idx, target_slot) in targets.iter_mut().enumerate() {
            let zone = self.heads[idx].zone;
            let zone_temp = match lookup_zone(env, zone) {
                Ok(zone) => zone.temperature_c,
                Err(err) => {
                    self.control_error = Some(HaresError::Equipment(format!(
                        "{}: {err}",
                        self.descriptor.name
                    )));
                    continue;
                }
            };
            if let Err(err) = self.heads[idx].thermostat.ensure_profile_setpoints(env) {
                self.control_error = Some(HaresError::Equipment(format!(
                    "{}: head '{}': {err}",
                    self.descriptor.name, self.heads[idx].config.head_id
                )));
                continue;
            }
            let dr_override = self.dr_runtime_override(idx);
            let saved_runtime = self.heads[idx].thermostat.runtime_setpoints;
            if dr_override.is_some() {
                self.heads[idx].thermostat.runtime_setpoints = dr_override;
            }
            let preview_result = self.heads[idx].thermostat.preview_mode_at(env, zone_temp);
            self.heads[idx].thermostat.runtime_setpoints = saved_runtime;
            let preview = match preview_result {
                Ok(mode) => Some(mode),
                Err(err) => {
                    self.control_error = Some(HaresError::Equipment(format!(
                        "{}: head '{}': {err}",
                        self.descriptor.name, self.heads[idx].config.head_id
                    )));
                    None
                }
            };
            *target_slot = self.head_call_target(env, idx, preview);
        }
        if self.control_error.is_none() {
            self.route_control_end_use(env, &targets, false);
        }
        self.scratch.active_targets = targets;
    }

    fn commit_control_targets(&mut self, env: &EnvironmentState) -> OperatingMode {
        let mut overall = OperatingMode::Off;
        let mut targets = std::mem::take(&mut self.scratch.active_targets);
        for target in targets.iter_mut() {
            *target = None;
        }
        for (idx, target_slot) in targets.iter_mut().enumerate() {
            let zone = self.heads[idx].zone;
            let zone_temp = match lookup_zone(env, zone) {
                Ok(zone) => zone.temperature_c,
                Err(err) => {
                    self.control_error = Some(HaresError::Equipment(format!(
                        "{}: {err}",
                        self.descriptor.name
                    )));
                    continue;
                }
            };
            if let Err(err) = self.heads[idx].thermostat.ensure_profile_setpoints(env) {
                self.control_error = Some(HaresError::Equipment(format!(
                    "{}: head '{}': {err}",
                    self.descriptor.name, self.heads[idx].config.head_id
                )));
                self.heads[idx].last_called_axis = None;
                continue;
            }
            let dr_override = self.dr_runtime_override(idx);
            let saved_runtime = self.heads[idx].thermostat.runtime_setpoints;
            if dr_override.is_some() {
                self.heads[idx].thermostat.runtime_setpoints = dr_override;
            }
            let mode_result = self.heads[idx].thermostat.update_mode_at(env, zone_temp);
            self.heads[idx].thermostat.runtime_setpoints = saved_runtime;
            self.record_cross_tier_warning(idx);
            let mode = match mode_result {
                Ok(mode) => Some(mode),
                Err(err) => {
                    self.control_error = Some(HaresError::Equipment(format!(
                        "{}: head '{}': {err}",
                        self.descriptor.name, self.heads[idx].config.head_id
                    )));
                    None
                }
            };
            let target = self.head_call_target(env, idx, mode);
            self.heads[idx].last_called_axis = target.map(|t| t.axis);
            if let Some(target) = target {
                match target.axis {
                    ThermostatAxis::Heating => {
                        if overall == OperatingMode::Off {
                            overall = OperatingMode::Heating;
                        }
                    }
                    ThermostatAxis::Cooling => overall = OperatingMode::Cooling,
                }
            }
            *target_slot = target;
        }
        if self.control_error.is_none() {
            self.route_control_end_use(env, &targets, true);
        }
        self.scratch.active_targets = targets;
        overall
    }

    fn record_cross_tier_warning(&mut self, idx: usize) {
        let Some((heating_c, cooling_c, required_gap_c)) =
            self.heads[idx].thermostat.take_cross_tier_warning()
        else {
            return;
        };
        let head_id = self.heads[idx].config.head_id.clone();
        let message = format!(
            "Multi Head Mini Split '{}' head '{head_id}': the resolved heating setpoint \
             {heating_c} C and cooling setpoint {cooling_c} C sit {gap} C apart, below the \
             required deadband {required_gap_c} C: the resolved heating and cooling tiers \
             cross, and the run can deliver heating and cooling on the same step",
            self.descriptor.name,
            gap = cooling_c - heating_c
        );
        tracing::warn!(
            equipment = %self.descriptor.name,
            head = %head_id,
            heating_c,
            cooling_c,
            required_gap_c,
            "{message}"
        );
        self.warnings
            .push(Warning::new(self.descriptor.name.clone(), message));
    }

    fn clear_step_transients(&mut self) {
        for head in &mut self.heads {
            head.pending_ideal = None;
        }
    }

    fn head_thermostat_setpoint_state(&self, head: &HeadRuntime) -> ThermostatSetpointState {
        let fsm = &head.thermostat;
        let scheduled = fsm
            .static_setpoints
            .with_schedule_override(fsm.schedule_setpoints);
        let explicit = fsm.runtime_setpoints.unwrap_or_default();
        let offset_c = match self.dr_level {
            DRLevel::Moderate => 1.0,
            DRLevel::High => 2.0,
            DRLevel::Critical => 3.0,
            DRLevel::Normal | DRLevel::GridEmergency => 0.0,
        };
        let dr_active = matches!(
            self.dr_level,
            DRLevel::Moderate | DRLevel::High | DRLevel::Critical
        );
        let runtime_heating_c = if dr_active {
            let base = explicit.heating_c.unwrap_or(scheduled.heating_c);
            Some(if base == HEATING_DISABLED_SETPOINT_C {
                base
            } else {
                base - offset_c
            })
        } else if self.dr_level == DRLevel::GridEmergency {
            None
        } else {
            explicit.heating_c
        };
        let runtime_cooling_c = if dr_active {
            let base = explicit.cooling_c.unwrap_or(scheduled.cooling_c);
            Some(if base == COOLING_DISABLED_SETPOINT_C {
                base
            } else {
                base + offset_c
            })
        } else if self.dr_level == DRLevel::GridEmergency {
            None
        } else {
            explicit.cooling_c
        };
        ThermostatSetpointState {
            scheduled_heating_c: Some(scheduled.heating_c),
            scheduled_cooling_c: Some(scheduled.cooling_c),
            runtime_heating_c,
            runtime_cooling_c,
        }
    }

    fn target_axis_for_head(&self, idx: usize) -> Option<ThermostatAxis> {
        self.scratch.active_targets[idx].map(|target| target.axis)
    }

    /// Outdoor mode arbitration over the joint ideal-capacity solve's per-zone
    /// capacities, never over stale `pending_ideal` state.
    fn preview_mode_from_solved(
        &self,
        env: &EnvironmentState,
        solved: &[crate::IdealZonePreview],
    ) -> OutdoorMode {
        let head_capacity = |head_idx: usize| -> f64 {
            if self.scratch.active_targets[head_idx].is_none() {
                return 0.0;
            }
            let zone = self.heads[head_idx].zone;
            solved
                .iter()
                .find(|entry| entry.zone == zone)
                .filter(|entry| entry.solved_capacity_w.is_finite())
                .map_or(0.0, |entry| entry.solved_capacity_w)
        };
        self.resolve_outdoor_mode_decision_with(
            env,
            |head_idx| head_capacity(head_idx).max(0.0),
            |head_idx| (-head_capacity(head_idx)).max(0.0),
        )
        .mode
    }

    fn zone_delivers_in_mode(
        &self,
        env: &EnvironmentState,
        zone: ZoneId,
        solved_capacity_w: f64,
        mode: OutdoorMode,
    ) -> bool {
        if !self.initialized || !solved_capacity_w.is_finite() || solved_capacity_w.abs() <= 1.0 {
            return false;
        }
        let Some(idx) = self.head_index_for_zone(zone) else {
            return false;
        };
        let direction = if solved_capacity_w > 0.0 {
            ThermostatAxis::Heating
        } else {
            ThermostatAxis::Cooling
        };
        let Some(call_axis) = self.target_axis_for_head(idx) else {
            return false;
        };
        if call_axis != direction {
            return false;
        }
        if self.heads[idx].mode_override == Some(OperatingMode::Off) {
            return false;
        }
        if !self.effective_globe_gates(env, direction) {
            return false;
        }
        let desired = match direction {
            ThermostatAxis::Heating => OutdoorMode::Heating,
            ThermostatAxis::Cooling => OutdoorMode::Cooling,
        };
        if mode != desired {
            return false;
        }
        let oat = env.weather.outdoor_temp_c;
        match direction {
            ThermostatAxis::Heating => {
                if self.config.max_oat_heating_c.is_some_and(|max| oat > max) {
                    return false;
                }
            }
            ThermostatAxis::Cooling => {
                if self
                    .config
                    .min_oat_compressor_cooling_c
                    .is_some_and(|min| oat < min)
                {
                    return false;
                }
            }
        }
        true
    }

    fn shrink_to_initialized(&self) -> crate::Result<()> {
        if !self.initialized {
            return Err(HaresError::Equipment(format!(
                "{}: Multi Head Mini Split must be initialized before use",
                self.descriptor.name
            )));
        }
        Ok(())
    }
}

impl Equipment for MultiHeadMiniSplit {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.warnings.clear();
        config
            .hvac_controller
            .validate_remote_dr_support(self.supports_remote_dr())?;
        self.controller = config.hvac_controller;
        let typed =
            config.require_typed::<MultiHeadMiniSplitConfig>(MULTI_HEAD_MINI_SPLIT_TYPE_NAME)?;
        typed.validate()?;
        let zone_map = config.zone_map.as_ref().ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: Multi Head Mini Split requires a zone map to resolve head zone keys",
                config.name
            ))
        })?;
        let mut resolved_heads: Vec<(ZoneId, HeadConfig)> = Vec::with_capacity(typed.heads.len());
        for head in &typed.heads {
            let zone = zone_map.id(&head.zone_key).ok_or_else(|| {
                HaresError::Equipment(format!(
                    "{}: head '{}' references unknown zone '{}'",
                    config.name, head.head_id, head.zone_key
                ))
            })?;
            resolved_heads.push((zone, head.clone()));
        }
        resolved_heads.sort_by(|(zone_a, head_a), (zone_b, head_b)| {
            zone_a
                .0
                .cmp(&zone_b.0)
                .then_with(|| head_a.head_id.cmp(&head_b.head_id))
        });
        for pair in resolved_heads.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(HaresError::Equipment(format!(
                    "{}: duplicate head zone {} across heads",
                    config.name, pair[0].0
                )));
            }
        }
        let mut canonical_config = typed.clone();
        canonical_config.heads = resolved_heads
            .iter()
            .map(|(_, head)| head.clone())
            .collect();
        let n = resolved_heads.len();
        let mut heads = Vec::with_capacity(n);
        let mut zone_ids = Vec::with_capacity(n);
        let mut head_ids = Vec::with_capacity(n);
        for (zone, head) in &resolved_heads {
            let mut fsm = ThermostatFsm::new(ThermalSetpoints {
                heating_c: head.setpoint.heating_setpoint_c.unwrap_or(20.0),
                cooling_c: head.setpoint.cooling_setpoint_c.unwrap_or(24.0),
            });
            fsm.thermostat.hysteresis_c = head.deadband_c.unwrap_or(1.0);
            if let Some(min_cycle) = head.setpoint.min_cycle_time_s {
                fsm.thermostat.min_cycle_time_s = min_cycle;
            }
            if let Some(min_on) = head.setpoint.min_on_time_s {
                fsm.min_on_time_s = min_on;
            }
            if let Some(min_off) = head.setpoint.min_off_time_s {
                fsm.min_off_time_s = min_off;
            }
            let identity_base = format!("{}:{}", config.name, head.head_id);
            if let Some(source) = head.setpoint.heating_setpoint_source.clone() {
                fsm.heating_setpoint_source = Some(source.into_runtime(
                    &config.bldg_id.to_string(),
                    &format!("{identity_base}:heating_setpoint_source"),
                ));
            }
            if let Some(source) = head.setpoint.cooling_setpoint_source.clone() {
                fsm.cooling_setpoint_source = Some(source.into_runtime(
                    &config.bldg_id.to_string(),
                    &format!("{identity_base}:cooling_setpoint_source"),
                ));
            }
            // Seed static setpoints from daily profiles before the initial
            // deadband check, matching HvacEquipment::init.
            let heating_seeded = matches!(
                &fsm.heating_setpoint_source,
                Some(ScheduleSource::DailyProfile { .. })
            );
            if let Some(ScheduleSource::DailyProfile { weekday, .. }) = &fsm.heating_setpoint_source
            {
                fsm.static_setpoints.heating_c = weekday[0];
            }
            let cooling_seeded = matches!(
                &fsm.cooling_setpoint_source,
                Some(ScheduleSource::DailyProfile { .. })
            );
            if let Some(ScheduleSource::DailyProfile { weekday, .. }) = &fsm.cooling_setpoint_source
            {
                fsm.static_setpoints.cooling_c = weekday[0];
            }
            let heating_named = head.setpoint.heating_setpoint_c.is_some() && !heating_seeded;
            let cooling_named = head.setpoint.cooling_setpoint_c.is_some() && !cooling_seeded;
            fsm.validate_configuration(env).map_err(|err| {
                HaresError::Equipment(format!("{}: head '{}': {err}", config.name, head.head_id))
            })?;
            fsm.static_setpoints = fsm
                .static_setpoints
                .reconcile_for_deadband_keeping_named(
                    fsm.thermostat.min_setpoint_gap_c(),
                    heating_named,
                    cooling_named,
                )
                .map_err(|err| {
                    HaresError::Equipment(format!(
                        "{}: head '{}': {err}",
                        config.name, head.head_id
                    ))
                })?;
            let rated_airflow_m3_s = head
                .airflow_m3_s
                .unwrap_or(crate::hvac::AIRFLOW_MSHP_COOLING_M3_S_PER_W * head.cooling_capacity_w);
            let w_rated = humidity_ratio_from_twb(
                AHRI_RATED_INDOOR_DB_C,
                AHRI_RATED_INDOOR_WB_C,
                RATED_PRESSURE_KPA * 1000.0,
            );
            let ao = coil_ao_factor(
                AHRI_RATED_INDOOR_DB_C,
                w_rated,
                RATED_PRESSURE_KPA,
                head.cooling_capacity_w,
                rated_airflow_m3_s,
                head.rated_shr,
            )
            .map_err(|err| {
                HaresError::Equipment(format!(
                    "{}: head '{}' coil Ao calibration failed: {err}",
                    config.name, head.head_id
                ))
            })?;
            zone_ids.push(*zone);
            head_ids.push(head.head_id.clone());
            heads.push(HeadRuntime {
                config: head.clone(),
                zone: *zone,
                ao,
                rated_airflow_m3_s,
                thermostat: fsm,
                mode_override: None,
                last_shr: None,
                last_adp_c: 0.0,
                last_bypass_factor: 0.0,
                last_delivery_q_w: 0.0,
                last_thermal_output_w: 0.0,
                last_sensible_cooling_w: 0.0,
                last_coil_sensible_cooling_w: 0.0,
                last_latent_cooling_w: 0.0,
                last_electric_w: 0.0,
                last_reactive_var: 0.0,
                last_unmet_heating_w: 0.0,
                last_unmet_cooling_w: 0.0,
                last_fan_w: 0.0,
                last_called_axis: None,
                pending_ideal: None,
            });
        }
        let cooling_axis = resolve_outdoor_axis(
            &canonical_config.cooling,
            canonical_config.cr_curve_cooling.as_ref(),
            canonical_config.piping_correction_factor_cooling,
            heads.iter().map(|h| h.config.cooling_capacity_w).sum(),
            &config.name,
            "cooling",
            &mut self.warnings,
        )?;
        let heating_axis = resolve_outdoor_axis(
            &canonical_config.heating,
            canonical_config.cr_curve_heating.as_ref(),
            canonical_config.piping_correction_factor_heating,
            heads.iter().map(|h| h.config.heating_capacity_w).sum(),
            &config.name,
            "heating",
            &mut self.warnings,
        )?;
        if matches!(
            canonical_config.cooling,
            OutdoorPerformanceModel::MultispeedStages(_)
        ) {
            self.warnings.push(Warning::new(
                config.name.as_str(),
                format!(
                    "{} cooling: MultispeedStages uses residential single-split MSHP curves as \
                     a multi-head inverter proxy, not manufacturer VRF system curves",
                    config.name
                ),
            ));
        }
        if matches!(
            canonical_config.heating,
            OutdoorPerformanceModel::MultispeedStages(_)
        ) {
            self.warnings.push(Warning::new(
                config.name.as_str(),
                format!(
                    "{} heating: MultispeedStages uses residential single-split MSHP curves as \
                     a multi-head inverter proxy, not manufacturer VRF system curves",
                    config.name
                ),
            ));
        }
        let master_head_index = match &canonical_config.mode_priority {
            ModePriority::MasterZone { master_head_id } => {
                head_ids.iter().position(|id| id == master_head_id)
            }
            _ => None,
        };
        let zip = crate::config::resolve_reactive_zip(config)?;
        let fan_zip = secondary_motor_zip(&zip, FAN_MOTOR_ZIP);
        self.zip = zip;
        self.fan_zip = fan_zip;
        self.zip_pf_cache = PowerFactorCache::new(self.zip.pf);
        self.fan_zip_pf_cache = PowerFactorCache::new(self.fan_zip.pf);
        self.config = canonical_config;
        self.canonical_zone_ids = zone_ids;
        self.head_ids = head_ids;
        self.master_head_index = master_head_index;
        self.cooling_axis = cooling_axis;
        self.heating_axis = heating_axis;
        self.heads = heads;
        let mut scratch = CondenserStepScratch::for_heads(n);
        let max_stage_count = [
            match &self.cooling_axis.model {
                physics::ResolvedOutdoorModel::Stages(stages) => stages.stage_capacities_w.len(),
                physics::ResolvedOutdoorModel::Vrf(_) => 1,
            },
            match &self.heating_axis.model {
                physics::ResolvedOutdoorModel::Stages(stages) => stages.stage_capacities_w.len(),
                physics::ResolvedOutdoorModel::Vrf(_) => 1,
            },
        ]
        .into_iter()
        .max()
        .unwrap_or(1);
        let stage_scratch_len = [
            scratch.fractions.len(),
            match &self.cooling_axis.model {
                physics::ResolvedOutdoorModel::Stages(stages) => stages.stage_capacities_w.len(),
                physics::ResolvedOutdoorModel::Vrf(_) => 0,
            },
            match &self.heating_axis.model {
                physics::ResolvedOutdoorModel::Stages(stages) => stages.stage_capacities_w.len(),
                physics::ResolvedOutdoorModel::Vrf(_) => 0,
            },
        ]
        .into_iter()
        .max()
        .unwrap_or(n);
        if stage_scratch_len > scratch.fractions.len() {
            scratch.fractions.resize(stage_scratch_len, 0.0);
        }
        self.scratch = scratch;
        for idx in 0..n {
            self.scratch.priorities[idx] = self.heads[idx].config.priority;
            self.scratch.zones[idx] = self.heads[idx].zone;
        }
        self.defrost_tracker = DefrostCycleTracker::new();
        self.active_mode = OutdoorMode::Off;
        self.last_non_off_mode = None;
        self.elapsed_since_reversal_s = 0.0;
        self.pan_heater_on = false;
        self.ctrl_duty_cycle = 1.0;
        self.ctrl_load_fraction = 1.0;
        self.ctrl_power_limit_w = None;
        self.ctrl_mode_override = None;
        self.dr_level = DRLevel::Normal;
        self.dr_load_fraction = 1.0;
        self.dr_duty_cycle = 1.0;
        self.dr_duration_remaining_s = None;
        self.max_capacity_fraction = 1.0;
        self.descriptor.zone = None;
        self.descriptor.end_use = EndUse::HVAC_HEATING;
        self.descriptor.telemetry_fields =
            all_telemetry_fields_for_stage_count(&self.head_ids, max_stage_count);
        let fields = self.descriptor.telemetry_fields.clone();
        self.telemetry = Telemetry::from_fields(&fields);
        self.telemetry_caches = MultiHeadTelemetryCaches::default();
        self.head_telemetry_keys = build_head_telemetry_keys(&self.head_ids);
        self.ports.clear();
        for &zone in &self.canonical_zone_ids {
            self.ports.push(PortDeclaration::thermal(zone));
        }
        for &zone in &self.canonical_zone_ids {
            self.ports.push(PortDeclaration::humidity(zone));
        }
        self.ports.push(PortDeclaration::electrical());
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        self.initialized = true;
        self.control_error = None;
        self.publish_current_values_to_outputs_and_telemetry();
        Ok(())
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        if !self.initialized {
            return;
        }
        self.compute_preview_targets(env);
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        if !self.initialized {
            return OperatingMode::Off;
        }
        if self.control_error.is_some() {
            return OperatingMode::Off;
        }
        self.commit_control_targets(env)
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        let result = self.step_inner(env, dt, ports);
        self.clear_step_transients();
        result
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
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
        if update.deadband_precision_c.is_some() {
            for head in &self.heads {
                head.thermostat
                    .validate_configured_hysteresis_candidate(candidate.deadband_precision_c())
                    .map_err(|err| {
                        self.wrap_head_error(&format!("head '{}'", head.config.head_id), err)
                    })?;
            }
        }
        Ok(candidate)
    }

    fn hvac_controller_update_changes(
        &self,
        update: HvacControllerUpdate,
        candidate: ResolvedHvacController,
    ) -> bool {
        self.controller_update_changes(update, candidate)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        let candidate = self.prepare_hvac_controller_update(update)?;
        if !self.controller_update_changes(update, candidate) {
            return Ok(false);
        }
        self.controller = candidate.metadata();
        if update.deadband_precision_c.is_some() {
            for head in &mut self.heads {
                head.thermostat
                    .apply_configured_hysteresis_c(candidate.deadband_precision_c());
            }
        }
        Ok(true)
    }

    fn thermostat_axes(&self) -> Option<ThermostatAxes> {
        Some(ThermostatAxes::Both)
    }

    fn thermostat_band_class(&self) -> Option<ThermostatBandClass> {
        Some(ThermostatBandClass::Cycling)
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        let head = self.heads.first()?;
        Some(self.head_thermostat_setpoint_state(head))
    }

    fn thermostat_setpoint_state_for_zone(&self, zone: ZoneId) -> Option<ThermostatSetpointState> {
        let idx = self.head_index_for_zone(zone)?;
        Some(self.head_thermostat_setpoint_state(&self.heads[idx]))
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        Some(1.0)
    }

    fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
        Some(true)
    }

    fn is_dual_mode_hvac(&self) -> bool {
        true
    }

    fn declared_end_uses(&self) -> &[EndUse] {
        &DECLARED_DUAL_END_USES
    }

    fn electric_power_for_end_use(&self, end_use: &EndUse) -> f64 {
        if *end_use == EndUse::HVAC_HEATING {
            self.last_electric_heating_w
        } else if *end_use == EndUse::HVAC_COOLING {
            self.last_electric_cooling_w
        } else {
            0.0
        }
    }

    fn zone_bindings(&self) -> crate::EquipmentZoneBindings<'_> {
        crate::EquipmentZoneBindings::Many(&self.canonical_zone_ids)
    }

    fn serves_hvac_zone(&self, zone: ZoneId) -> bool {
        self.canonical_zone_ids.contains(&zone)
    }

    fn per_zone_thermal_output_w(&self, zone: ZoneId) -> Option<f64> {
        self.head_index_for_zone(zone)
            .map(|idx| self.heads[idx].last_thermal_output_w)
    }

    fn per_zone_hvac_electric_w(&self, zone: ZoneId) -> Option<f64> {
        self.head_index_for_zone(zone)
            .map(|idx| self.heads[idx].last_electric_w)
    }

    fn per_zone_unmet_sensible_w(&self, zone: ZoneId) -> Option<(f64, f64)> {
        self.head_index_for_zone(zone).map(|idx| {
            (
                self.heads[idx].last_unmet_heating_w,
                self.heads[idx].last_unmet_cooling_w,
            )
        })
    }

    fn per_zone_setpoints_c(&self, zone: ZoneId) -> Option<(f64, f64)> {
        self.head_index_for_zone(zone).map(|idx| {
            let setpoints = self.control_setpoints(idx);
            (setpoints.heating_c, setpoints.cooling_c)
        })
    }

    fn has_multiple_ideal_targets(&self) -> bool {
        true
    }

    fn ideal_targets(&self, out: &mut Vec<crate::IdealTarget>) {
        for target in self.scratch.active_targets.iter().flatten() {
            out.push(*target);
        }
    }

    fn ideal_target(&self) -> Option<(ZoneId, f64)> {
        None
    }

    fn preview_hvac_call(&self, _env: &EnvironmentState) -> bool {
        // A target alone does not imply delivery: outdoor-mode arbitration or
        // the reversal lock can suppress every calling head. Defer the window
        // decision to the zone-scoped solved-capacity delivery predicate.
        false
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        self.canonical_zone_ids.iter().any(|zone| {
            let solved = [crate::IdealZonePreview {
                zone: *zone,
                target_c,
                solved_capacity_w,
            }];
            self.ideal_capacity_has_delivery_for_zone(env, *zone, &solved)
        })
    }

    fn ideal_capacities_have_delivery(
        &self,
        env: &EnvironmentState,
        solved: &[crate::IdealZonePreview],
    ) -> bool {
        let mode = self.preview_mode_from_solved(env, solved);
        solved
            .iter()
            .any(|entry| self.zone_delivers_in_mode(env, entry.zone, entry.solved_capacity_w, mode))
    }

    fn ideal_capacity_has_delivery_for_zone(
        &self,
        env: &EnvironmentState,
        zone: ZoneId,
        solved: &[crate::IdealZonePreview],
    ) -> bool {
        let Some(entry) = solved.iter().find(|entry| entry.zone == zone) else {
            return false;
        };
        let mode = self.preview_mode_from_solved(env, solved);
        self.zone_delivers_in_mode(env, zone, entry.solved_capacity_w, mode)
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w,
                degraded,
            }) => {
                let idx = self.head_index_for_zone(*zone).ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "Multi Head Mini Split '{}': unknown zone {} in IdealCapacityForZone",
                        self.descriptor.name, zone.0
                    ))
                })?;
                self.heads[idx].pending_ideal = Some((*capacity_w, *degraded));
            }
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                let idx = self.head_index_for_zone(*zone).ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "Multi Head Mini Split '{}': unknown zone {} in ZoneThermalSetpoint",
                        self.descriptor.name, zone.0
                    ))
                })?;
                let translated = ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: *heating_setpoint_c,
                    cooling_setpoint_c: *cooling_setpoint_c,
                    deadband_c: *deadband_c,
                };
                self.heads[idx]
                    .thermostat
                    .apply_thermal_setpoint_signal(&translated)?;
            }
            ControlSignal::ZoneThermalSetpointDelta {
                zone,
                heating_delta_c,
                cooling_delta_c,
            } => {
                let idx = self.head_index_for_zone(*zone).ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "Multi Head Mini Split '{}': unknown zone {} in ZoneThermalSetpointDelta",
                        self.descriptor.name, zone.0
                    ))
                })?;
                let translated = ControlSignal::ThermalSetpointDelta {
                    heating_delta_c: *heating_delta_c,
                    cooling_delta_c: *cooling_delta_c,
                };
                self.heads[idx]
                    .thermostat
                    .apply_thermal_setpoint_signal(&translated)?;
            }
            ControlSignal::ZoneModeOverride { zone, mode } => {
                let idx = self.head_index_for_zone(*zone).ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "Multi Head Mini Split '{}': unknown zone {} in ZoneModeOverride",
                        self.descriptor.name, zone.0
                    ))
                })?;
                self.heads[idx].mode_override = *mode;
            }
            ControlSignal::IdealCapacity { .. } => {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': unscoped IdealCapacity is ambiguous; use IdealCapacityForZone",
                    self.descriptor.name
                )));
            }
            ControlSignal::ThermalSetpoint { .. } | ControlSignal::ThermalSetpointDelta { .. } => {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': unscoped setpoint signal is ambiguous; use a zone-scoped signal",
                    self.descriptor.name
                )));
            }
            ControlSignal::ModeOverride { mode } => {
                self.ctrl_mode_override = Some(*mode);
            }
            ControlSignal::ModeOverrideRelease => {
                self.ctrl_mode_override = None;
            }
            ControlSignal::DutyCycle { on_fraction, .. } => {
                self.ctrl_duty_cycle = *on_fraction;
            }
            ControlSignal::LoadFraction { fraction } => {
                self.ctrl_load_fraction = *fraction;
            }
            ControlSignal::PowerLimit { max_power_w, .. } => {
                self.ctrl_power_limit_w = Some(*max_power_w);
            }
            ControlSignal::DemandResponse { level, duration_s } => {
                let (level, duration_s) = demand_response_command(*level, *duration_s);
                self.apply_dr_level(level);
                self.dr_duration_remaining_s = duration_s;
            }
            ControlSignal::MaxCapacityFraction { fraction } => {
                self.max_capacity_fraction = *fraction;
            }
            ControlSignal::NonHvacZoneInput { .. } => {}
            _ => {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': unsupported control signal {signal:?}",
                    self.descriptor.name
                )));
            }
        }
        Ok(())
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        crate::validate_equipment_signal(self, signal)?;
        match signal {
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity { zone, .. })
            | ControlSignal::ZoneThermalSetpoint { zone, .. }
            | ControlSignal::ZoneThermalSetpointDelta { zone, .. }
            | ControlSignal::ZoneModeOverride { zone, .. } => {
                if self.head_index_for_zone(*zone).is_none() {
                    return Err(HaresError::Equipment(format!(
                        "Multi Head Mini Split '{}': unknown zone {} in {signal:?}",
                        self.descriptor.name, zone.0
                    )));
                }
            }
            ControlSignal::IdealCapacity { .. }
            | ControlSignal::ThermalSetpoint { .. }
            | ControlSignal::ThermalSetpointDelta { .. } => {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': unscoped signal {signal:?} is ambiguous; use a zone-scoped signal",
                    self.descriptor.name
                )));
            }
            _ => {}
        }
        Ok(())
    }

    fn checkpoint_version() -> u32 {
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        let state = MultiHeadCheckpointState {
            topology: self
                .canonical_zone_ids
                .iter()
                .zip(&self.head_ids)
                .map(|(zone, id)| (zone.0, id.clone()))
                .collect(),
            outdoor: OutdoorCheckpointState {
                active_mode: self.active_mode,
                last_non_off_mode: self.last_non_off_mode,
                elapsed_since_reversal_s: self.elapsed_since_reversal_s,
                pan_heater_on: self.pan_heater_on,
                defrost_tracker: self.defrost_tracker.clone(),
                ctrl_duty_cycle: self.ctrl_duty_cycle,
                ctrl_load_fraction: self.ctrl_load_fraction,
                ctrl_power_limit_w: self.ctrl_power_limit_w,
                ctrl_mode_override: self.ctrl_mode_override,
                dr_level: self.dr_level,
                dr_load_fraction: self.dr_load_fraction,
                dr_duty_cycle: self.dr_duty_cycle,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                max_capacity_fraction: self.max_capacity_fraction,
                controller: self.controller,
            },
            heads: self
                .heads
                .iter()
                .map(|head| HeadCheckpointState {
                    mode: head.thermostat.mode,
                    runtime_setpoints: head.thermostat.runtime_setpoints,
                    last_mode_switch_at: head.thermostat.last_mode_switch_at,
                    mode_start_at: head.thermostat.mode_start_at,
                    thermostat_hysteresis_c: head.thermostat.thermostat.hysteresis_c,
                    configured_hysteresis_c: head.thermostat.configured_hysteresis_c(),
                    mode_override: head.mode_override,
                    last_shr: head.last_shr,
                    last_adp_c: head.last_adp_c,
                    last_bypass_factor: head.last_bypass_factor,
                    last_delivery_q_w: head.last_delivery_q_w,
                    last_thermal_output_w: head.last_thermal_output_w,
                    last_sensible_cooling_w: head.last_sensible_cooling_w,
                    last_coil_sensible_cooling_w: head.last_coil_sensible_cooling_w,
                    last_latent_cooling_w: head.last_latent_cooling_w,
                    last_electric_w: head.last_electric_w,
                    last_reactive_var: head.last_reactive_var,
                    last_unmet_heating_w: head.last_unmet_heating_w,
                    last_unmet_cooling_w: head.last_unmet_cooling_w,
                    last_fan_w: head.last_fan_w,
                    last_called_axis: head.last_called_axis,
                    heating_source_state: head
                        .thermostat
                        .heating_setpoint_source
                        .as_ref()
                        .map(hares_types::ScheduleSource::capture_state)
                        .unwrap_or(ScheduleSourceState::Stateless),
                    cooling_source_state: head
                        .thermostat
                        .cooling_setpoint_source
                        .as_ref()
                        .map(hares_types::ScheduleSource::capture_state)
                        .unwrap_or(ScheduleSourceState::Stateless),
                })
                .collect(),
            last_operating_mode: self.last_operating_mode,
            last_electric_w: self.last_electric_w,
            last_reactive_var: self.last_reactive_var,
            last_thermal_output_w: self.last_thermal_output_w,
            last_sensible_cooling_w: self.last_sensible_cooling_w,
            last_latent_cooling_w: self.last_latent_cooling_w,
            last_cop: self.last_cop,
            last_main_power_w: self.last_main_power_w,
            last_electric_heating_w: self.last_electric_heating_w,
            last_electric_cooling_w: self.last_electric_cooling_w,
            last_nominal_draw_w: self.last_nominal_draw_w,
            last_speed_index: self.last_speed_index,
            last_plr: self.last_plr,
            last_plf: self.last_plf,
            last_rtf: self.last_rtf,
            last_defrost_active: self.last_defrost_active,
            last_crankcase_w: self.last_crankcase_w,
            last_pan_heater_w: self.last_pan_heater_w,
        };
        try_save_versioned(
            &state,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            MULTI_HEAD_MINI_SPLIT_TYPE_NAME,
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
        crate::serial::rollback_core_snapshot(
            state,
            "Multi Head Mini Split",
            self.descriptor().id,
            |snap| {
                snap.extra_none("Multi Head Mini Split", self.descriptor().id)?;
                self.load_state(&snap.checkpoint)?;
                self.telemetry.clone_from(&snap.telemetry);
                self.core_output.clone_from(&snap.core_output);
                Ok(())
            },
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: MultiHeadCheckpointState = load_versioned(
            state,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            MULTI_HEAD_MINI_SPLIT_TYPE_NAME,
            self.descriptor().id,
        )?;
        let topology: Vec<(u16, String)> = self
            .canonical_zone_ids
            .iter()
            .zip(&self.head_ids)
            .map(|(zone, id)| (zone.0, id.clone()))
            .collect();
        decoded.validate(&self.descriptor.name, &topology)?;
        decoded
            .outdoor
            .controller
            .validate_remote_dr_support(self.supports_remote_dr())?;
        let speed_mode = match decoded.last_operating_mode {
            OperatingMode::Cooling => OutdoorMode::Cooling,
            OperatingMode::Off | OperatingMode::Standby => decoded
                .outdoor
                .last_non_off_mode
                .unwrap_or(OutdoorMode::Heating),
            _ => OutdoorMode::Heating,
        };
        let speed_axis = match speed_mode {
            OutdoorMode::Cooling => &self.cooling_axis,
            OutdoorMode::Heating | OutdoorMode::Off => &self.heating_axis,
        };
        let speed_stage_count = match &speed_axis.model {
            physics::ResolvedOutdoorModel::Vrf(_) => 1,
            physics::ResolvedOutdoorModel::Stages(stages) => stages.stage_capacities_w.len(),
        };
        if usize::from(decoded.last_speed_index) >= speed_stage_count {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split checkpoint: speed index {} is outside the {speed_mode:?} axis's {speed_stage_count} stages",
                decoded.last_speed_index
            )));
        }
        // Pre-validate every fallible per-head restore on a clone before any
        // committed state mutates.
        let mut candidate_fsms: Vec<ThermostatFsm> = Vec::with_capacity(self.heads.len());
        for (idx, saved) in decoded.heads.iter().enumerate() {
            let head_context = format!("heads[{idx}] ('{}')", decoded.topology[idx].1);
            let mut fsm = self.heads[idx].thermostat.clone();
            fsm.restore_band_state(
                saved.configured_hysteresis_c,
                saved.thermostat_hysteresis_c,
                saved.runtime_setpoints,
            )
            .map_err(|err| {
                self.wrap_head_error(
                    &head_context,
                    HaresError::Equipment(format!("checkpoint thermostat restore failed: {err}")),
                )
            })?;
            fsm.mode = saved.mode;
            fsm.last_mode_switch_at = saved.last_mode_switch_at;
            fsm.mode_start_at = saved.mode_start_at;
            fsm.runtime_setpoints = saved.runtime_setpoints;
            fsm.clear_control_preparation();
            match (
                &mut fsm.heating_setpoint_source,
                &saved.heating_source_state,
            ) {
                (Some(source), state) => source.restore_state(state).map_err(|err| {
                    self.wrap_head_error(
                        &head_context,
                        HaresError::Equipment(format!(
                            "checkpoint heating schedule restore failed: {err}"
                        )),
                    )
                })?,
                (None, ScheduleSourceState::Stateless) => {}
                (None, _) => {
                    return Err(self.wrap_head_error(
                        &head_context,
                        HaresError::Equipment(
                            "checkpoint carries a heating schedule state with no source"
                                .to_string(),
                        ),
                    ));
                }
            }
            match (
                &mut fsm.cooling_setpoint_source,
                &saved.cooling_source_state,
            ) {
                (Some(source), state) => source.restore_state(state).map_err(|err| {
                    self.wrap_head_error(
                        &head_context,
                        HaresError::Equipment(format!(
                            "checkpoint cooling schedule restore failed: {err}"
                        )),
                    )
                })?,
                (None, ScheduleSourceState::Stateless) => {}
                (None, _) => {
                    return Err(self.wrap_head_error(
                        &head_context,
                        HaresError::Equipment(
                            "checkpoint carries a cooling schedule state with no source"
                                .to_string(),
                        ),
                    ));
                }
            }
            candidate_fsms.push(fsm);
        }
        // Commit outdoor state.
        self.active_mode = decoded.outdoor.active_mode;
        self.last_non_off_mode = decoded.outdoor.last_non_off_mode;
        self.elapsed_since_reversal_s = decoded.outdoor.elapsed_since_reversal_s;
        self.pan_heater_on = decoded.outdoor.pan_heater_on;
        self.defrost_tracker = decoded.outdoor.defrost_tracker.clone();
        self.ctrl_duty_cycle = decoded.outdoor.ctrl_duty_cycle;
        self.ctrl_load_fraction = decoded.outdoor.ctrl_load_fraction;
        self.ctrl_power_limit_w = decoded.outdoor.ctrl_power_limit_w;
        self.ctrl_mode_override = decoded.outdoor.ctrl_mode_override;
        self.dr_level = decoded.outdoor.dr_level;
        self.dr_load_fraction = decoded.outdoor.dr_load_fraction;
        self.dr_duty_cycle = decoded.outdoor.dr_duty_cycle;
        self.dr_duration_remaining_s = decoded.outdoor.dr_duration_remaining_s;
        self.max_capacity_fraction = decoded.outdoor.max_capacity_fraction;
        self.controller = decoded.outdoor.controller;
        let restored_label_mode = match decoded.outdoor.active_mode {
            OutdoorMode::Off => decoded
                .outdoor
                .last_non_off_mode
                .unwrap_or(OutdoorMode::Heating),
            mode => mode,
        };
        self.route_end_use_by_outdoor_mode(restored_label_mode);
        for (idx, saved) in decoded.heads.iter().enumerate() {
            let head = &mut self.heads[idx];
            head.thermostat = candidate_fsms[idx].clone();
            head.mode_override = saved.mode_override;
            head.last_shr = saved.last_shr;
            head.last_adp_c = saved.last_adp_c;
            head.last_bypass_factor = saved.last_bypass_factor;
            head.last_delivery_q_w = saved.last_delivery_q_w;
            head.last_thermal_output_w = saved.last_thermal_output_w;
            head.last_sensible_cooling_w = saved.last_sensible_cooling_w;
            head.last_coil_sensible_cooling_w = saved.last_coil_sensible_cooling_w;
            head.last_latent_cooling_w = saved.last_latent_cooling_w;
            head.last_electric_w = saved.last_electric_w;
            head.last_reactive_var = saved.last_reactive_var;
            head.last_unmet_heating_w = saved.last_unmet_heating_w;
            head.last_unmet_cooling_w = saved.last_unmet_cooling_w;
            head.last_fan_w = saved.last_fan_w;
            head.last_called_axis = saved.last_called_axis;
            head.pending_ideal = None;
        }
        self.last_operating_mode = decoded.last_operating_mode;
        self.last_electric_w = decoded.last_electric_w;
        self.last_reactive_var = decoded.last_reactive_var;
        self.last_thermal_output_w = decoded.last_thermal_output_w;
        self.last_sensible_cooling_w = decoded.last_sensible_cooling_w;
        self.last_latent_cooling_w = decoded.last_latent_cooling_w;
        self.last_cop = decoded.last_cop;
        self.last_main_power_w = decoded.last_main_power_w;
        self.last_electric_heating_w = decoded.last_electric_heating_w;
        self.last_electric_cooling_w = decoded.last_electric_cooling_w;
        self.last_nominal_draw_w = decoded.last_nominal_draw_w;
        self.last_speed_index = decoded.last_speed_index;
        self.last_plr = decoded.last_plr;
        self.last_plf = decoded.last_plf;
        self.last_rtf = decoded.last_rtf;
        self.last_defrost_active = decoded.last_defrost_active;
        self.last_crankcase_w = decoded.last_crankcase_w;
        self.last_pan_heater_w = decoded.last_pan_heater_w;
        self.control_error = None;
        self.scratch.active_targets.fill(None);
        self.publish_current_values_to_outputs_and_telemetry();
        Ok(())
    }

    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        let cross_tier_deadband_events = self
            .heads
            .iter_mut()
            .map(|head| head.thermostat.take_cross_tier_deadband_count())
            .sum();
        EquipmentHealthCounts {
            cross_tier_deadband_events,
            ..Default::default()
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        for idx in 0..self.heads.len() {
            self.record_cross_tier_warning(idx);
        }
        out.append(&mut self.warnings);
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        let rated_capacity_w = self.cooling_axis.rated_capacity_w();
        let rated_eir = match &self.config.cooling {
            OutdoorPerformanceModel::VrfSysCurve(config) => config.rated_eir,
            OutdoorPerformanceModel::MultispeedStages(config) => {
                config.stage_eirs.last().copied().unwrap_or(0.0)
            }
        };
        vec![
            hares_types::ResolvedParameter::new(
                "rated_capacity_w",
                rated_capacity_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "rated_eir",
                rated_eir,
                hares_types::Unit::Dimensionless,
            ),
        ]
    }

    fn is_initialized(&self) -> bool {
        self.initialized
    }

    fn mark_initialized(&mut self) {
        self.initialized = true;
    }

    fn unmark_initialized(&mut self) {
        self.initialized = false;
    }
}

/// Register the composite class in the equipment registry.
pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        MULTI_HEAD_MINI_SPLIT_TYPE_NAME,
        Box::new(|config| Box::new(MultiHeadMiniSplit::new(config))),
    );
}

#[cfg(test)]
mod tests;
