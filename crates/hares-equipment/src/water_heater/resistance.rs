//! Electric resistance water heater model.

use std::borrow::Cow;
use std::time::Duration;

use chrono::Timelike;
use hares_physics::water_density_kg_m3;
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, ElectricalService, ElectricalStandard,
    EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage, FluidNodeId,
    FluidType, FuelType, HaresError, HeatTransferDirection, LoopId, OperatingMode,
    PortContribution, PortDeclaration, PortSlots, ScheduleSource, ScheduleSourceState,
    ServicePhase, Telemetry, TelemetryField, TelemetrySlotCache, ThermalCategory, UsageGroup,
    Warning, demand_response_command, telemetry_keys as tk, validate_usage_multiplier,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::schedule_helpers::{capture_schedule_source_state, restore_optional_source};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

use super::siting::{self, Siting};
use super::tank::{StratifiedTank, StratifiedTankConfig, TemperedDrawConfig, TemperedDrawInputs};
use super::{
    hysteresis_call, parse_usize, resolve_storage_step_inputs, restored_tank_deadband_c,
    step_setpoint_c, tank_thermostat_update, weighted_average_tank_temp,
};
use crate::config::{constructor_equipment_id, equipment_id_from_config};
use crate::hvac::helpers::loop_id_from_config;

/// Element priority control mode for dual-element electric resistance water heaters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ElementPriorityMode {
    /// Upper element (master) locks out lower element (slave) when firing.
    /// This is the standard wiring for most residential electric water heaters.
    #[default]
    MasterSlave,
    /// Both elements operate independently based on their own thermostat calls.
    Simultaneous,
}

/// The branch circuit resolved against the dwelling's electrical service:
/// the phase-appropriate voltage, the phase count, the continuous derate
/// and the resulting combined-power limit [W].
#[derive(Debug, Clone, Copy, PartialEq)]
struct ResolvedBranch {
    voltage_v: f64,
    breaker_a: u32,
    phase_count: u8,
    derate: f64,
    limit_w: f64,
}

use super::wh_config::{BranchCircuitConfig, ElectricResistanceWaterHeaterConfig};
use super::{
    DEFAULT_CONDUCTIVITY_W_M_K, DEFAULT_MAX_TANK_TEMP_C, DEFAULT_SETPOINT_C,
    DEFAULT_TANK_DIAMETER_M, DEFAULT_TANK_HEIGHT_M, DEFAULT_TANK_VOLUME_M3, DEFAULT_UA_W_PER_K,
};

const DEFAULT_DEADBAND_C: f64 = 5.555_555_556; // 10°F (OCHRE default)
const DEFAULT_ELEMENT_POWER_W: f64 = 4_500.0;
const RESISTANCE_WH_CHECKPOINT_VERSION: u32 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResistanceWhState {
    setpoint_c: f64,
    target_setpoint_c: f64,
    deadband_c: f64,
    upper_element_on: bool,
    lower_element_on: bool,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    element_priority: ElementPriorityMode,
    tank_state: Vec<u8>,
    tank_avg_temp_c: f64,
    upper_element_power_w: f64,
    lower_element_power_w: f64,
    max_combined_power_w: Option<f64>,
    electric_w: f64,
    reactive_power_var: f64,
    draw_flow_rate_kg_s: f64,
    // --- Demand response state ---
    dr_level: DRLevel,
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    // --- Schedule-source positions (the draws and cursors a restore
    // continues from) ---
    draw_source_state: Option<ScheduleSourceState>,
    mains_source_state: Option<ScheduleSourceState>,
    appliance_draw_source_state: Option<ScheduleSourceState>,
    runtime_usage_multiplier: f64,
}

pub struct ResistanceWH {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    tank: StratifiedTank,
    upper_node: usize,
    lower_node: usize,
    upper_element_power_w: f64,
    lower_element_power_w: f64,
    /// Maximum total element power (W) before clamping in Simultaneous mode.
    max_combined_power_w: Option<f64>,
    setpoint_c: f64,
    deadband_c: f64,
    /// The configured setpoint and deadband, which the release form restores.
    configured_setpoint_c: f64,
    configured_deadband_c: f64,
    /// The configured base tank UA and add-on jacket R-value, retained for
    /// resolved-parameter read-back.
    configured_ua_w_per_k: f64,
    configured_jacket_r_value_m2_k_w: Option<f64>,
    max_tank_temp_c: f64,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    element_priority: ElementPriorityMode,
    upper_element_on: bool,
    lower_element_on: bool,
    loop_id: LoopId,
    fluid_type: FluidType,
    mains_temp_c: f64,
    draw_flow_rate_kg_s: f64,
    draw_l_per_min_source: Option<ScheduleSource>,
    mains_temp_c_source: Option<ScheduleSource>,
    /// The wet appliances' untempered draw [kg/s], from its schedule column.
    appliance_draw_source: Option<ScheduleSource>,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// the element's draw evaluates the row's real polynomial at the bus
    /// voltage through the recorded deep-sag form (the impedance share,
    /// P = V²/R), and the delivered heat follows the draw; Q comes from
    /// `ZipLoad::reactive_var`.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    // --- Setpoint ramp rate ---
    target_setpoint_c: f64,
    setpoint_ramp_rate_c_per_s: Option<f64>,
    // --- TMV tempered draw ---
    /// Fixture delivery temperature for TMV blending (°C). Default 40.6°C.
    fixture_delivery_temp_c: f64,
    /// Hot-draw delivery temperature (°C). Defaults to setpoint.
    hot_draw_temp_c: Option<f64>,
    // --- Demand response state ---
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    dr_level: DRLevel,
    // Transient load fraction from LoadFraction control signal; reset each step.
    ctrl_load_fraction: f64,
    /// Latched runtime DHW usage multiplier (default 1.0).
    runtime_usage_multiplier: f64,
    /// The zone or no-zone location the tank sits in, resolved at init.
    siting: Siting,
    /// Tracks hourly/daily draw volumes for observer capture and invariant checks.
    draw_tracker: super::DrawVolumeTracker,
    /// The dwelling's live electrical service, handed over immediately before
    /// [`Equipment::init`] and refreshed after each live service mutation.
    /// Runtime-only: never part of the checkpoint.
    electrical_service: Option<ElectricalService>,
    /// The declared branch circuit, retained from the typed config at init so
    /// live service mutations and checkpoint restores can validate against it.
    /// Immutable init-time configuration: never part of the checkpoint.
    branch_circuit: Option<BranchCircuitConfig>,
    /// Warnings raised at init (branch-circuit adequacy), cleared at the
    /// start of [`ResistanceWH::init_typed`] and drained by
    /// [`Equipment::drain_warnings`]. Runtime-only: never checkpointed.
    warnings: Vec<Warning>,
    telemetry_caches: ResistanceWhTelemetryCaches,
}

/// Slot caches for the resistance water heater's per-step telemetry writes,
/// so a steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct ResistanceWhTelemetryCaches {
    tank_avg_temp_c: TelemetrySlotCache,
    upper_element_power_w: TelemetrySlotCache,
    lower_element_power_w: TelemetrySlotCache,
    electric_kw: TelemetrySlotCache,
    element_kw: TelemetrySlotCache,
    electric_power_w: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    draw_flow_rate_kg_s: TelemetrySlotCache,
    unmet_load_w: TelemetrySlotCache,
    outlet_temp_c: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
}

/// Emit the structured branch-circuit overload warning event shared by
/// initialization and live electrical-service commit.
pub(crate) fn emit_branch_overload_tracing(
    equipment_id: u32,
    equipment_name: &str,
    combined_w: f64,
    branch_limit_w: f64,
    branch_voltage_v: f64,
    branch_breaker_a: u32,
) {
    warn!(
        equipment_id,
        equipment_name = %equipment_name,
        combined_w,
        branch_limit_w,
        branch_voltage_v,
        branch_breaker_a,
        "simultaneous-element draw exceeds the branch-circuit limit"
    );
}

/// Emit the structured IEC-unverified branch-circuit warning event shared by
/// initialization and live electrical-service commit.
pub(crate) fn emit_iec_branch_unverified_tracing(
    equipment_id: u32,
    equipment_name: &str,
    combined_w: f64,
) {
    warn!(
        equipment_id,
        equipment_name = %equipment_name,
        combined_w,
        "simultaneous-element branch-circuit adequacy is unverified: \
         no branch_circuit is configured on an IEC service"
    );
}

/// The human name of a service phase, for an error naming the incompatible
/// branch and service.
fn phase_label(phase: ServicePhase) -> &'static str {
    match phase {
        ServicePhase::SplitPhase => "split-phase",
        ServicePhase::SinglePhase => "single-phase",
        ServicePhase::ThreePhaseWye => "three-phase wye",
    }
}

/// Parse an `element_priority_mode` override (case/whitespace-insensitive).
///
/// An unrecognised value is a configuration error, not silently
/// `MasterSlave`: the mode decides whether both heating elements can draw
/// power at once (NEC interlock behaviour depends on it).
fn parse_element_priority_mode(mode: Option<&str>) -> Result<ElementPriorityMode, HaresError> {
    let Some(s) = mode else {
        return Ok(ElementPriorityMode::MasterSlave);
    };
    match crate::config::normalize_config_name(s).as_str() {
        "simultaneous" => Ok(ElementPriorityMode::Simultaneous),
        "masterslave" => Ok(ElementPriorityMode::MasterSlave),
        _ => Err(HaresError::Equipment(format!(
            "invalid element_priority_mode '{s}': expected Simultaneous or MasterSlave \
             (case/whitespace/underscore-insensitive)"
        ))),
    }
}

impl ResistanceWH {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let siting = Siting::from_constructor_config(&config);
        // Pre-init placeholder: init requires the config's loop id (the
        // allocator's assignment) and re-declares the ports from it.
        let loop_id = loop_id_from_config(&config, &["loop_id", "dhw_loop_id"]).unwrap_or_default();
        let n_nodes = parse_usize(config.get_f64("tank_nodes"))
            .unwrap_or(6)
            .clamp(1, 12);
        let upper_node = parse_usize(config.get_f64("upper_element_node"))
            .unwrap_or(0)
            .min(n_nodes - 1);
        let lower_node = parse_usize(config.get_f64("lower_element_node"))
            .unwrap_or(n_nodes - 1)
            .min(n_nodes - 1);

        let tank = StratifiedTank::new(StratifiedTankConfig {
            n_nodes,
            height_m: DEFAULT_TANK_HEIGHT_M,
            diameter_m: DEFAULT_TANK_DIAMETER_M,
            ua_w_per_k: DEFAULT_UA_W_PER_K,
            conductivity_w_m_k: DEFAULT_CONDUCTIVITY_W_M_K,
            initial_temp_c: DEFAULT_SETPOINT_C,
            element_nodes: [Some(upper_node), Some(lower_node)],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })
        .expect("default resistance water-heater tank config must be valid");

        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::WATER_HEATING,
                equipment_type: Cow::Borrowed("Resistance Water Heater"),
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
            upper_node,
            lower_node,
            upper_element_power_w: DEFAULT_ELEMENT_POWER_W,
            lower_element_power_w: DEFAULT_ELEMENT_POWER_W,
            max_combined_power_w: None,
            setpoint_c: DEFAULT_SETPOINT_C,
            deadband_c: DEFAULT_DEADBAND_C,
            configured_setpoint_c: DEFAULT_SETPOINT_C,
            configured_deadband_c: DEFAULT_DEADBAND_C,
            configured_ua_w_per_k: DEFAULT_UA_W_PER_K,
            configured_jacket_r_value_m2_k_w: None,
            max_tank_temp_c: DEFAULT_MAX_TANK_TEMP_C,
            duty_cycle: 1.0,
            mode_override: None,
            element_priority: ElementPriorityMode::default(),
            upper_element_on: false,
            lower_element_on: false,
            loop_id,
            fluid_type: FluidType::Water,
            mains_temp_c: 10.0,
            draw_flow_rate_kg_s: 0.0,
            draw_l_per_min_source: None,
            mains_temp_c_source: None,
            appliance_draw_source: None,
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            target_setpoint_c: DEFAULT_SETPOINT_C,
            setpoint_ramp_rate_c_per_s: None,
            fixture_delivery_temp_c: super::DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            hot_draw_temp_c: None,
            dr_setpoint_offset_c: 0.0,
            dr_load_fraction: 1.0,
            dr_duration_remaining_s: None,
            dr_level: DRLevel::Normal,
            ctrl_load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            siting,
            draw_tracker: super::DrawVolumeTracker::new(),
            electrical_service: None,
            branch_circuit: None,
            warnings: Vec::new(),
            telemetry_caches: ResistanceWhTelemetryCaches::default(),
        }
    }

    /// The control setpoint for a candidate base setpoint: the freeze
    /// protection can hold the tank at 2 C, and the DR setback rides on top.
    fn effective_setpoint_for(&self, env: &EnvironmentState, base_setpoint_c: f64) -> f64 {
        // The freeze protection: a period zeroing the water_heater row
        // holds the tank at 2 C, not off, so standby losses continue.
        step_setpoint_c(env, base_setpoint_c + self.dr_setpoint_offset_c)
    }

    fn effective_setpoint_c(&self, env: &EnvironmentState) -> f64 {
        self.effective_setpoint_for(env, self.setpoint_c)
    }

    /// The thermostat's calls evaluated against a candidate base setpoint,
    /// so a ramp preview and the committed step agree on the mode.
    fn thermostat_calls_at(&self, env: &EnvironmentState, base_setpoint_c: f64) -> (bool, bool) {
        let upper_temp = self.tank.node_temps()[self.upper_node];
        // OCHRE averages the lower node with the node directly above it (when n_nodes >= 3)
        // to reduce sensitivity to single-node temperature spikes.
        let lower_temp = self.lower_sensor_temp();
        let effective_sp = self.effective_setpoint_for(env, base_setpoint_c);
        let upper_call = hysteresis_call(
            upper_temp,
            effective_sp,
            self.deadband_c,
            self.upper_element_on,
        );
        let lower_call = hysteresis_call(
            lower_temp,
            effective_sp,
            self.deadband_c,
            self.lower_element_on,
        );
        (upper_call, lower_call)
    }

    /// Returns the temperature used by the lower thermostat.
    ///
    /// When the tank has at least 3 nodes, averages the lower node with the node
    /// directly above it (index `lower_node - 1`), matching OCHRE behavior.
    fn lower_sensor_temp(&self) -> f64 {
        let temps = self.tank.node_temps();
        let n = temps.len();
        if n >= 3 && self.lower_node > 0 {
            (temps[self.lower_node] + temps[self.lower_node - 1]) * 0.5
        } else {
            temps[self.lower_node]
        }
    }
}

impl ResistanceWH {
    /// The setpoint the upcoming step will commit, previewed without
    /// mutating `self.setpoint_c`. With no ramp rate configured this is the
    /// committed setpoint, bit for bit.
    fn ramped_setpoint_c(&self, dt_s: f64) -> f64 {
        match self.setpoint_ramp_rate_c_per_s {
            Some(rate) => {
                super::ramp_limited_setpoint(self.setpoint_c, self.target_setpoint_c, rate, dt_s)
            }
            None => self.setpoint_c,
        }
    }

    /// Evaluate the safety cutout, DR/override/duty gate, grid-outage gate,
    /// thermostat, and element-priority dispatch against a candidate base
    /// setpoint, updating the element flags and returning the operating mode.
    /// Mutates no setpoint state.
    fn evaluate_control(&mut self, env: &EnvironmentState, base_setpoint_c: f64) -> OperatingMode {
        // Safety cutout: force off if ANY node is non-finite or exceeds the
        // maximum tank temperature. A high-limit aquastat/thermal fuse responds
        // to the hottest point in the tank.
        let high_limit_tripped = self
            .tank
            .node_temps()
            .iter()
            .any(|&temp| !temp.is_finite() || temp > self.max_tank_temp_c);
        if high_limit_tripped {
            self.upper_element_on = false;
            self.lower_element_on = false;
            return OperatingMode::Off;
        }

        // DR GridEmergency full shed or explicit Off override.
        if self.dr_load_fraction <= 0.0
            || matches!(self.mode_override, Some(OperatingMode::Off))
            || self.duty_cycle <= 0.0
        {
            self.upper_element_on = false;
            self.lower_element_on = false;
            return OperatingMode::Off;
        }

        // Grid outage (de-energized bus): the heating elements have no supply
        // power, so no electrical heat can enter the tank. Gating here (the
        // root of element dispatch) keeps the energy balance consistent:
        // previously only the *reported* electric draw was zeroed while the
        // tank still received full element heat. Thermostat hysteresis
        // resumes normally once power returns. Islanded (battery/generator-
        // backed) homes keep an energized bus and are not affected; see
        // `GridState::bus_energized` and docs/outage-behavior.md.
        if !env.grid.bus_energized(self.electrical_bus_id()) {
            self.upper_element_on = false;
            self.lower_element_on = false;
            return OperatingMode::Off;
        }

        let (upper_call, lower_call) = self.thermostat_calls_at(env, base_setpoint_c);
        match self.element_priority {
            ElementPriorityMode::MasterSlave => {
                self.upper_element_on = upper_call;
                // Slave lockout: lower cannot fire while upper is firing.
                self.lower_element_on = !self.upper_element_on && lower_call;
            }
            ElementPriorityMode::Simultaneous => {
                self.upper_element_on = upper_call;
                self.lower_element_on = lower_call;
            }
        }

        if self.upper_element_on || self.lower_element_on {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        }
    }

    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        self.warnings.clear();
        let c = config.require_typed::<ElectricResistanceWaterHeaterConfig>(
            "Electric Resistance Water Heater",
        )?;
        c.validate()?;

        // Preserve-when-absent: an absent `equipment_id` key keeps the
        // descriptor's existing (assembly-injected) identity instead of
        // clobbering it — `None` from the tri-state reader means "not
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
            "Electric Resistance Water Heater",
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
        self.upper_node = if n_nodes >= 12 { 2 } else { 0 };
        self.lower_node = if n_nodes >= 12 {
            9
        } else {
            n_nodes.saturating_sub(1)
        };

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
            initial_temp_c: c
                .initial_tank_temp_c
                .unwrap_or(c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C)),
            element_nodes: [Some(self.upper_node), Some(self.lower_node)],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })?;

        let capacity_w = c
            .element_power_w
            .or(c.heating_capacity_w)
            .unwrap_or(DEFAULT_ELEMENT_POWER_W);
        self.upper_element_power_w = capacity_w.max(0.0);
        self.lower_element_power_w = capacity_w.max(0.0);

        self.setpoint_c = c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C);
        self.deadband_c = c.deadband_c.unwrap_or(DEFAULT_DEADBAND_C);
        self.configured_setpoint_c = self.setpoint_c;
        self.configured_deadband_c = self.deadband_c;
        self.max_tank_temp_c = c.max_tank_temp_c.unwrap_or(DEFAULT_MAX_TANK_TEMP_C);
        self.duty_cycle = 1.0;
        self.mode_override = None;
        self.element_priority = parse_element_priority_mode(c.element_priority_mode.as_deref())?;
        self.max_combined_power_w = c.max_combined_power_w;
        self.branch_circuit = c.branch_circuit;
        let service = self
            .electrical_service
            .unwrap_or_else(ElectricalService::north_america_split_phase);
        let branch_warnings = self.assess_branch_circuit(service, true)?;
        for staged in branch_warnings {
            staged.emit_tracing(self.descriptor.id, self.descriptor.name.as_str());
            self.warnings.push(staged.into_warning());
        }
        self.upper_element_on = false;
        self.lower_element_on = false;

        self.mains_temp_c = super::require_mains_temp_c(env, "Electric Resistance Water Heater")?;
        self.draw_flow_rate_kg_s = c.draw_flow_rate_kg_s.unwrap_or(0.0);
        self.draw_l_per_min_source = c.draw_flow_rate_source.clone().map(|s| {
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

        self.setpoint_ramp_rate_c_per_s =
            c.max_setpoint_ramp_rate_c_per_min.map(|rate| rate / 60.0);
        self.target_setpoint_c = self.setpoint_c;

        self.fixture_delivery_temp_c = c
            .fixture_delivery_temp_c
            .unwrap_or(super::DEFAULT_FIXTURE_DELIVERY_TEMP_C);
        self.hot_draw_temp_c = c.hot_draw_temp_c;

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
        Ok(())
    }

    /// Assess the branch circuit against `service`.
    ///
    /// An explicit circuit is always resolved against the service, so an
    /// incompatible phase count or an out-of-tolerance voltage fails whatever
    /// the element priority. The overload warning itself is simultaneous-only:
    /// master-slave operation interlocks the elements, so their draws cannot
    /// combine on one branch. An absent NEC circuit falls back to the
    /// residential default; absent on an IEC service it raises an
    /// unverified-adequacy warning rather than inventing a breaker rating.
    ///
    /// `collect_warnings` gates the adequacy warnings so a pre-flight that only
    /// checks compatibility allocates no warning text; compatibility is always
    /// checked. The helper is pure: it neither mutates the heater nor logs.
    fn assess_branch_circuit(
        &self,
        service: ElectricalService,
        collect_warnings: bool,
    ) -> crate::Result<Vec<crate::ElectricalServiceWarning>> {
        let simultaneous = self.element_priority == ElementPriorityMode::Simultaneous;
        let effective_combined_w = (self.upper_element_power_w + self.lower_element_power_w)
            .min(self.max_combined_power_w.unwrap_or(f64::INFINITY));
        let mut warnings = Vec::new();
        match self.branch_circuit {
            Some(bc) => {
                let branch = self.resolve_branch(&service, &bc)?;
                if collect_warnings && simultaneous && effective_combined_w > branch.limit_w {
                    warnings.push(self.branch_overload_warning(effective_combined_w, &branch));
                }
            }
            None if !simultaneous => {}
            None => match service.standard {
                ElectricalStandard::Nec => {
                    // The residential default branch: 30 A, single phase, an
                    // 80% continuous derate (NEC 422.13 / 422.10(A)) at the
                    // service's phase-appropriate voltage (240 V on the
                    // default split-phase service, giving 5,760 W).
                    let default = BranchCircuitConfig {
                        voltage_v: None,
                        breaker_a: 30,
                        phase_count: Some(1),
                        continuous_derate: Some(0.80),
                    };
                    let branch = self.resolve_branch(&service, &default)?;
                    if collect_warnings && effective_combined_w > branch.limit_w {
                        warnings.push(self.branch_overload_warning(effective_combined_w, &branch));
                    }
                }
                ElectricalStandard::Iec => {
                    if collect_warnings {
                        warnings.push(crate::ElectricalServiceWarning::iec_branch_unverified(
                            Warning::new(
                                self.descriptor.name.as_str(),
                                format!(
                                    "simultaneous-element branch-circuit adequacy is unverified: no \
                                     branch_circuit is configured and an IEC service has no default \
                                     breaker rating to check {effective_combined_w:.0} W of combined \
                                     element draw against; configure branch_circuit to enable the check"
                                ),
                            ),
                            effective_combined_w,
                        ));
                    }
                }
            },
        }
        Ok(warnings)
    }

    /// Whether the candidate service changes any branch-relevant field
    /// (`phase`, `line_to_neutral_v`, `line_to_line_v`, `standard`) relative to
    /// the service this heater was last handed. Ampacity-only changes leave
    /// branch adequacy untouched, so pre-flight suppresses their warnings.
    fn branch_relevant_service_changed(&self, candidate: ElectricalService) -> bool {
        let Some(current) = self.electrical_service else {
            return true;
        };
        current.phase != candidate.phase
            || current.line_to_neutral_v != candidate.line_to_neutral_v
            || current.line_to_line_v != candidate.line_to_line_v
            || current.standard != candidate.standard
    }

    /// Resolve `bc` against `service` into the phase-appropriate branch
    /// circuit, failing closed on a phase count the service cannot supply
    /// or a voltage more than 5% from the service's valid branch voltage.
    ///
    /// On a three-phase wye service, an omitted `voltage_v` for a single-phase
    /// branch defaults to `service.line_to_neutral_v`; an explicit `voltage_v`
    /// is accepted if it is within 5% of either `service.line_to_neutral_v` or
    /// `service.line_to_line_v` (for example, a 120 V line-to-neutral or 208 V
    /// line-to-line single-phase circuit on a 208Y/120 V service).
    fn resolve_branch(
        &self,
        service: &ElectricalService,
        bc: &BranchCircuitConfig,
    ) -> crate::Result<ResolvedBranch> {
        let phase_count =
            bc.phase_count
                .unwrap_or(if service.phase == ServicePhase::ThreePhaseWye {
                    3
                } else {
                    1
                });
        if phase_count == 3 && service.phase != ServicePhase::ThreePhaseWye {
            return Err(HaresError::Equipment(format!(
                "resistance_wh: branch_circuit.phase_count 3 is incompatible with a \
                 {} service, which supplies no three-phase branch",
                phase_label(service.phase)
            )));
        }
        let voltage_v = match (service.phase, phase_count) {
            (ServicePhase::ThreePhaseWye, 1) => {
                let v_ln = service.line_to_neutral_v;
                match bc.voltage_v {
                    None => v_ln,
                    Some(v) => {
                        let within_ln = (v_ln * 0.95..=v_ln * 1.05).contains(&v);
                        let within_ll = service
                            .line_to_line_v
                            .is_some_and(|v_ll| (v_ll * 0.95..=v_ll * 1.05).contains(&v));
                        if !within_ln && !within_ll {
                            return Err(HaresError::Equipment(match service.line_to_line_v {
                                Some(v_ll) => format!(
                                    "resistance_wh: branch_circuit.voltage_v ({v} V) is more than \
                                     5% from the resolved three-phase wye single-phase service \
                                     voltages ({v_ln} V line-to-neutral or {v_ll} V line-to-line)"
                                ),
                                None => format!(
                                    "resistance_wh: branch_circuit.voltage_v ({v} V) is more than \
                                     5% from the resolved service phase voltage ({v_ln} V)"
                                ),
                            }));
                        }
                        v
                    }
                }
            }
            _ => {
                let phase_voltage_v = match service.phase {
                    ServicePhase::ThreePhaseWye => service
                        .line_to_line_v
                        .unwrap_or_else(|| 3.0_f64.sqrt() * service.line_to_neutral_v),
                    ServicePhase::SplitPhase => service
                        .line_to_line_v
                        .unwrap_or(2.0 * service.line_to_neutral_v),
                    ServicePhase::SinglePhase => service.line_to_neutral_v,
                };
                let voltage_v = bc.voltage_v.unwrap_or(phase_voltage_v);
                if !(phase_voltage_v * 0.95..=phase_voltage_v * 1.05).contains(&voltage_v) {
                    return Err(HaresError::Equipment(format!(
                        "resistance_wh: branch_circuit.voltage_v ({voltage_v} V) is more than 5% \
                         from the resolved service phase voltage ({phase_voltage_v} V)"
                    )));
                }
                voltage_v
            }
        };
        let derate = bc.continuous_derate.unwrap_or(match service.standard {
            ElectricalStandard::Nec => 0.80,
            ElectricalStandard::Iec => 1.0,
        });
        let phases_factor = if phase_count == 3 {
            3.0_f64.sqrt()
        } else {
            1.0
        };
        Ok(ResolvedBranch {
            voltage_v,
            breaker_a: bc.breaker_a,
            phase_count,
            derate,
            limit_w: voltage_v * f64::from(bc.breaker_a) * derate * phases_factor,
        })
    }

    /// Build the staged warning that the combined element draw exceeds the
    /// resolved branch-circuit limit, carrying the structured tracing fields.
    fn branch_overload_warning(
        &self,
        effective_combined_w: f64,
        branch: &ResolvedBranch,
    ) -> crate::ElectricalServiceWarning {
        crate::ElectricalServiceWarning::branch_overload(
            Warning::new(
                self.descriptor.name.as_str(),
                format!(
                    "simultaneous elements draw {effective_combined_w:.0} W, above the \
                     {voltage:.0} V / {breaker} A / {phases}-phase / {derate:.0}% continuous \
                     branch-circuit limit of {limit:.0} W; reduce the element power, clamp \
                     max_combined_power_w, or enlarge the branch circuit",
                    voltage = branch.voltage_v,
                    breaker = branch.breaker_a,
                    phases = branch.phase_count,
                    derate = branch.derate * 100.0,
                    limit = branch.limit_w,
                ),
            ),
            effective_combined_w,
            branch.limit_w,
            branch.voltage_v,
            branch.breaker_a,
        )
    }

    /// Override the runtime max_tank_temp_c safety limit.
    /// Intended for tests that need to trigger the safety cutout at a specific
    /// temperature below the configured setpoint.
    pub fn set_max_tank_temp_c(&mut self, temp_c: f64) {
        self.max_tank_temp_c = temp_c;
    }
}

impl Equipment for ResistanceWH {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            self.draw_l_per_min_source.as_ref(),
            self.mains_temp_c_source.as_ref(),
            self.appliance_draw_source.as_ref(),
        ])
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        let mut sources = [
            self.draw_l_per_min_source.as_mut(),
            self.mains_temp_c_source.as_mut(),
            self.appliance_draw_source.as_mut(),
        ];
        Ok(crate::schedule_helpers::remap_schedule_sources(
            &mut sources,
            remaps,
        ))
    }

    fn checkpoint_version() -> u32 {
        RESISTANCE_WH_CHECKPOINT_VERSION
    }

    fn usage_group(&self) -> Option<UsageGroup> {
        Some(UsageGroup::WaterHeaters)
    }

    fn reset_stochastic_state(&mut self) {
        // The draw, mains and appliance sources at their seeds and
        // cursors: the production phase reads them from the construction
        // position, whatever the warm-up drew.
        if let Some(source) = self.draw_l_per_min_source.as_mut() {
            source.reset();
        }
        if let Some(source) = self.mains_temp_c_source.as_mut() {
            source.reset();
        }
        if let Some(source) = self.appliance_draw_source.as_mut() {
            source.reset();
        }
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        let mut parameters = vec![
            hares_types::ResolvedParameter::new(
                "heating_capacity_w",
                self.upper_element_power_w,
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
            class: "Electric Resistance Water Heater".to_string(),
            instance_name: self.descriptor.name.clone(),
            hot_supply_temp_c: self.hot_draw_temp_c.unwrap_or(self.configured_setpoint_c),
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

    fn set_electrical_service(&mut self, service: ElectricalService) {
        self.electrical_service = Some(service);
    }

    fn validate_electrical_service(
        &self,
        service: ElectricalService,
    ) -> crate::Result<Vec<crate::ElectricalServiceWarning>> {
        let collect_warnings = self.branch_relevant_service_changed(service);
        self.assess_branch_circuit(service, collect_warnings)
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        // The thermal pipeline invokes update_control multiple times per
        // timestep (Step 1c and Step 2a); preview the ramped setpoint the
        // upcoming step commits without advancing committed state. `step`
        // owns the single dt-driven commit.
        let preview_sp = self.ramped_setpoint_c(env.time_step_secs());
        if self.setpoint_ramp_rate_c_per_s.is_none() {
            return self.evaluate_control(env, preview_sp);
        }
        // A preview must not become the prior hysteresis state for a later
        // control pass or target reversal. `step` commits the element flags
        // with the setpoint; until then they remain at the last stepped state.
        let upper_element_on = self.upper_element_on;
        let lower_element_on = self.lower_element_on;
        let mode = self.evaluate_control(env, preview_sp);
        self.upper_element_on = upper_element_on;
        self.lower_element_on = lower_element_on;
        mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let ambient_c = self.siting.dry_bulb_c(env, &self.descriptor.name)?;
        let draw_l_per_min_source = self.draw_l_per_min_source.as_mut();
        let mains_temp_c_source = self.mains_temp_c_source.as_mut();
        let (mains_temp_c, draw_flow_rate_kg_s) = resolve_storage_step_inputs(
            env,
            &self.descriptor.name,
            self.mains_temp_c,
            self.draw_flow_rate_kg_s,
            draw_l_per_min_source,
            mains_temp_c_source,
        )?;
        // The wet appliances' untempered draw rides its own schedule column
        // beside the tempered fixture draw: the full hot withdrawal, at the
        // hot supply temperature, never mixed with cold mains.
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
        let draws = super::scale_dhw_draws(
            &self.descriptor.name,
            draw_flow_rate_kg_s,
            appliance_draw_kg_s,
            self.runtime_usage_multiplier,
        )?;
        let total_draw_kg_s = draws.total_kg_s;
        let rho_top = water_density_kg_m3(self.tank.node_temps()[0]);
        let tempered_flow_m3_s =
            super::dhw_flow_m3_s(&self.descriptor.name, draws.fixture_kg_s, rho_top)?;
        let hot_flow_m3_s =
            super::dhw_flow_m3_s(&self.descriptor.name, draws.appliance_kg_s, rho_top)?;
        // Validate the draw-derived values before control or tank state mutates.
        super::validate_storage_draw_volumes_l(
            &self.descriptor.name,
            total_draw_kg_s,
            rho_top,
            dt,
            &self.draw_tracker,
            env.civil_time().hour(),
        )?;

        // The thermal pipeline runs `update_control` twice before this step
        // (Step 1c and Step 2a), so the single dt-driven ramp commit lives
        // here: committing once advances the setpoint by exactly one
        // dt-scaled ramp step per timestep, and the preview in
        // `update_control` keeps repeated calls idempotent.
        let step_sp = self.ramped_setpoint_c(dt.as_secs_f64());
        self.setpoint_c = step_sp;
        let mode = self.evaluate_control(env, step_sp);
        let ctrl_duty =
            (self.duty_cycle * self.dr_load_fraction * self.ctrl_load_fraction).clamp(0.0, 1.0);
        // The control setpoint for the step, after the ramp-rate limit and the
        // DR setback plus the `UnavailablePeriods` freeze protection:
        // ideal-capacity sizing must target it, not the raw configured one.
        let effective_sp = self.effective_setpoint_c(env);

        // Ideal capacity mode (coarse timesteps >= 5 min): compute the fraction
        // of rated power needed to maintain tank temperature at setpoint, matching
        // OCHRE's WaterHeater.solve_ideal_capacity(). This produces time-averaged
        // power instead of full on/off cycling spikes.
        let use_ideal = env.time_res.num_seconds() >= 300;
        let (mut upper_power_w, mut lower_power_w) = if use_ideal && mode == OperatingMode::Heating
        {
            let dt_s = dt.as_secs_f64();
            let up = if self.upper_element_on && self.upper_element_power_w > 0.0 {
                let ideal_w = self.tank.ideal_capacity_for_node(
                    self.upper_node,
                    effective_sp,
                    ambient_c,
                    dt_s,
                );
                self.upper_element_power_w
                    * (ideal_w / self.upper_element_power_w).clamp(0.0, 1.0)
                    * ctrl_duty
            } else {
                0.0
            };
            let lo = if self.lower_element_on && self.lower_element_power_w > 0.0 {
                let ideal_w = self.tank.ideal_capacity_for_node(
                    self.lower_node,
                    effective_sp,
                    ambient_c,
                    dt_s,
                );
                self.lower_element_power_w
                    * (ideal_w / self.lower_element_power_w).clamp(0.0, 1.0)
                    * ctrl_duty
            } else {
                0.0
            };
            (up, lo)
        } else {
            let up = if self.upper_element_on {
                self.upper_element_power_w * ctrl_duty
            } else {
                0.0
            };
            let lo = if self.lower_element_on {
                self.lower_element_power_w * ctrl_duty
            } else {
                0.0
            };
            (up, lo)
        };

        // Clamp combined power in Simultaneous mode when max_combined_power_w is set.
        // Upper element has priority; lower element duty is limited by remaining
        // capacity. This matches OCHRE's duty-clamping approach: the upper
        // element receives as much of its required power as the ceiling
        // permits, and the lower element is bounded by whatever remains.
        if self.element_priority == ElementPriorityMode::Simultaneous
            && let Some(max_w) = self.max_combined_power_w
        {
            let combined = upper_power_w + lower_power_w;
            if combined > max_w {
                upper_power_w = upper_power_w.min(max_w);
                lower_power_w = lower_power_w.min((max_w - upper_power_w).max(0.0));
            }
        }

        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the element is a resistor and its class row is
        // pure impedance, so the draw evaluates the row's real polynomial
        // at the ACTUAL bus voltage (P = V²/R through the Z share, the
        // row's declared shares honored), and the delivered heat is the
        // scaled draw: the element converts electric to heat at unity, so
        // the tank receives exactly the watts a reduced-voltage element can
        // deliver. The control composition above (duty, DR, the combined
        // clamp) acts on the rated draw; the voltage response multiplies
        // the result (the two multiplications commute).
        let voltage_multiplier = self
            .zip
            .deep_sag_real_multiplier(env.grid.bus_voltage_pu(self.electrical_bus_id()));
        let upper_power_w = upper_power_w * voltage_multiplier;
        let lower_power_w = lower_power_w * voltage_multiplier;
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the elements heat and draw for the
        // energized fraction, and the remainder is switchover-unserved
        // energy. The tank's passive UA losses still advance over the full
        // step.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w =
            availability.unserved(upper_power_w) + availability.unserved(lower_power_w);
        let upper_power_w = availability.served(upper_power_w);
        let lower_power_w = availability.served(lower_power_w);

        let mut heat_buf = [(0usize, 0.0f64); 2];
        let mut n = 0;
        if upper_power_w > 0.0 {
            heat_buf[n] = (self.upper_node, upper_power_w);
            n += 1;
        }
        if lower_power_w > 0.0 {
            heat_buf[n] = (self.lower_node, lower_power_w);
            n += 1;
        }
        let heat_injections = &heat_buf[..n];

        // Use step_tempered: TMV mixes hot tank water with cold mains to deliver
        // at fixture_delivery_temp_c, reducing the actual hot-water withdrawal.
        let hot_draw_temp_c = self.hot_draw_temp_c.unwrap_or(self.setpoint_c);
        let tmv = TemperedDrawConfig {
            tempered_draw_temp_c: self.fixture_delivery_temp_c,
            hot_draw_temp_c,
            setpoint_temp_c: self.setpoint_c,
        };
        let draw = self.tank.step_tempered(
            TemperedDrawInputs {
                ambient_temp_c: ambient_c,
                tempered_flow_m3_s,
                hot_flow_m3_s,
                mains_temp_c,
            },
            heat_injections,
            tmv,
            dt,
        )?;

        // Track the volume at the post-step top-node density, preserving the
        // established observer arithmetic at every runtime multiplier.
        let draw_volume_l = super::storage_observer_draw_volume_l(
            &self.descriptor.name,
            total_draw_kg_s,
            self.tank.node_temps()[0],
            dt,
        )?;
        self.draw_tracker.accumulate(
            &self.descriptor.name,
            draw_volume_l,
            env.civil_time().hour(),
        )?;

        // Grid outage is gated at the root in `evaluate_control` (elements are
        // forced off when the bus is de-energized), so delivered tank heat and metered draw
        // are always consistent here.
        let electric_power_w = upper_power_w + lower_power_w;
        // Q from the already-computed (voltage-scaled) real power, per the
        // component doctrine (see `hvac::reactive`). pf = 1.0 (resistive
        // element) yields exactly 0.0 kVAR.
        let reactive_power_var = self.zip.reactive_var_cached(
            &self.zip_pf_cache,
            electric_power_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        if electric_power_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: electric_power_w,
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        if total_draw_kg_s > 0.0 {
            ports.accumulate(&PortContribution::Fluid {
                loop_id: self.loop_id,
                flow_rate_kg_s: total_draw_kg_s,
                supply_temp_c: draw.outlet_temp_c,
                return_temp_c: mains_temp_c,
                fluid_type: self.fluid_type,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;
        }

        // Jacket loss: tank skin heat flows into the heater's zone; a heater
        // in a location with no modeled zone loses it to that ambient.
        let skin_loss_w = self.tank.skin_loss_w();
        if let Some(zone) = self.descriptor.zone
            && skin_loss_w.abs() > 1e-3
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: skin_loss_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::JacketLoss,
            })?;
        }

        let avg_temp_c =
            weighted_average_tank_temp(self.tank.node_temps(), self.tank.node_volumes_m3());
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.tank_avg_temp_c,
            tk::TANK_AVG_TEMP_C,
            avg_temp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.upper_element_power_w,
            tk::UPPER_ELEMENT_POWER_W,
            upper_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.lower_element_power_w,
            tk::LOWER_ELEMENT_POWER_W,
            lower_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.element_kw,
            tk::ELEMENT_KW,
            electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_power_w,
            tk::ELECTRIC_POWER_W,
            electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.draw_flow_rate_kg_s,
            tk::DRAW_FLOW_RATE_KG_S,
            total_draw_kg_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.unmet_load_w,
            tk::UNMET_LOAD_W,
            draw.unmet_load_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.outlet_temp_c,
            tk::OUTLET_TEMP_C,
            draw.outlet_temp_c,
        );
        let has_nonzero_flow = electric_power_w > 0.0;
        let mode = mode.resolve_idle(has_nonzero_flow, None);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            if mode == OperatingMode::Heating {
                1.0
            } else {
                0.0
            },
        );
        self.tank.update_node_telemetry(&mut self.telemetry);
        let core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption((electric_power_w).max(0.0))),
                reactive_power_var: Some(reactive_power_var),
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
        self.core_output = core_output;

        // Advance the DR duration once per step, at the step's end: the
        // thermal pipeline calls `update_control` before and after control
        // dispatch, so a countdown that lived there would burn several
        // timesteps of the event per step. The step whose interval the
        // event covers stays shed, and the release lands on the next
        // step's control pass.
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

    fn stored_energy_j(&self) -> Option<f64> {
        Some(self.tank.stored_energy_j())
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::continuity::capture_storage_continuity(
            &self.tank,
            self.draw_l_per_min_source.as_ref(),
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
                draw: &mut self.draw_l_per_min_source,
                mains: &mut self.mains_temp_c_source,
                appliance: &mut self.appliance_draw_source,
            },
            &mut self.warnings,
        )?;
        self.setpoint_c = self.configured_setpoint_c;
        self.target_setpoint_c = self.configured_setpoint_c;
        self.deadband_c = self.configured_deadband_c;
        self.duty_cycle = 1.0;
        self.mode_override = None;
        self.upper_element_on = false;
        self.lower_element_on = false;
        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.ctrl_load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.draw_tracker = super::DrawVolumeTracker::new();
        self.telemetry = default_telemetry();
        self.tank.register_node_telemetry(&mut self.telemetry);
        self.telemetry.insert(tk::TANK_AVG_TEMP_C, mean_tank_temp_c);
        self.telemetry_caches = ResistanceWhTelemetryCaches::default();
        self.core_output = CoreOutput::default();
        Ok(())
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &ResistanceWhState {
                setpoint_c: self.setpoint_c,
                target_setpoint_c: self.target_setpoint_c,
                deadband_c: self.deadband_c,
                upper_element_on: self.upper_element_on,
                lower_element_on: self.lower_element_on,
                duty_cycle: self.duty_cycle,
                mode_override: self.mode_override,
                element_priority: self.element_priority,
                tank_state: self.tank.save_state()?,
                tank_avg_temp_c: self.telemetry.get(tk::TANK_AVG_TEMP_C).unwrap_or(0.0),
                upper_element_power_w: self.telemetry.get(tk::UPPER_ELEMENT_POWER_W).unwrap_or(0.0),
                lower_element_power_w: self.telemetry.get(tk::LOWER_ELEMENT_POWER_W).unwrap_or(0.0),
                max_combined_power_w: self.max_combined_power_w,
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                reactive_power_var: self.telemetry.get(tk::REACTIVE_POWER_KVAR).unwrap_or(0.0),
                draw_flow_rate_kg_s: self.telemetry.get(tk::DRAW_FLOW_RATE_KG_S).unwrap_or(0.0),
                dr_level: self.dr_level,
                dr_setpoint_offset_c: self.dr_setpoint_offset_c,
                dr_load_fraction: self.dr_load_fraction,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                draw_source_state: self
                    .draw_l_per_min_source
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
            "ResistanceWH",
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
        crate::serial::rollback_core_snapshot(state, "ResistanceWH", self.descriptor().id, |snap| {
            snap.extra_none("ResistanceWH", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: ResistanceWhState = load_versioned(
            state,
            Self::checkpoint_version(),
            "ResistanceWH",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier = super::restore_runtime_usage_multiplier(
            "ResistanceWH",
            decoded.runtime_usage_multiplier,
        )?;
        self.setpoint_c = decoded.setpoint_c;
        self.target_setpoint_c = decoded.target_setpoint_c;
        self.deadband_c = restored_tank_deadband_c(decoded.deadband_c)?;
        self.upper_element_on = decoded.upper_element_on;
        self.lower_element_on = decoded.lower_element_on;
        self.duty_cycle = decoded.duty_cycle;
        self.mode_override = decoded.mode_override;
        self.element_priority = decoded.element_priority;
        self.max_combined_power_w = decoded.max_combined_power_w;
        self.dr_level = decoded.dr_level;
        self.dr_setpoint_offset_c = decoded.dr_setpoint_offset_c;
        self.dr_load_fraction = decoded.dr_load_fraction;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        restore_optional_source(&mut self.draw_l_per_min_source, decoded.draw_source_state)?;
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
        self.telemetry
            .insert(tk::UPPER_ELEMENT_POWER_W, decoded.upper_element_power_w);
        self.telemetry
            .insert(tk::LOWER_ELEMENT_POWER_W, decoded.lower_element_power_w);
        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry.insert(tk::ELEMENT_KW, decoded.electric_w);
        self.telemetry
            .insert(tk::ELECTRIC_POWER_W, decoded.electric_w);
        self.telemetry
            .insert(tk::REACTIVE_POWER_KVAR, decoded.reactive_power_var);
        self.telemetry
            .insert(tk::DRAW_FLOW_RATE_KG_S, decoded.draw_flow_rate_kg_s);
        self.telemetry.insert(
            tk::OPERATING_MODE,
            if decoded.upper_element_on || decoded.lower_element_on {
                1.0
            } else {
                0.0
            },
        );
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal (the pair the step
        // published was guard-valid, and the checkpoint carries both
        // faces): the flows from the checkpointed `electric_w`/
        // `reactive_power_var`, the mode re-derived by the step's own
        // rule (`evaluate_control`'s element dispatch -> `resolve_idle` on
        // the restored flow). `CoreOutput::default()` (all fields `None`)
        // violates the capability-presence rules for every field the
        // descriptor declares (ELECTRIC/REACTIVE/HAS_MODE) — the restore
        // contract is that a checkpoint restores a state the workspace's
        // own `validate_core_contract` accepts.
        let has_nonzero_flow = decoded.electric_w > 0.0;
        let restored_mode = if decoded.upper_element_on || decoded.lower_element_on {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        }
        .resolve_idle(has_nonzero_flow, None);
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
                    let sp = update.setpoint_c(self.target_setpoint_c, self.configured_setpoint_c);
                    self.target_setpoint_c = sp;
                    if self.setpoint_ramp_rate_c_per_s.is_none() {
                        self.setpoint_c = sp;
                    }
                }
                self.deadband_c = update.deadband_c(self.deadband_c, self.configured_deadband_c);
            }
            ControlSignal::DutyCycle { on_fraction, .. } => {
                if !on_fraction.is_finite() || !(0.0..=1.0).contains(on_fraction) {
                    return Err(HaresError::Control(format!(
                        "invalid duty cycle for ResistanceWH: {on_fraction}"
                    )));
                }
                self.duty_cycle = *on_fraction;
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
                // Clamp element power to respect the limit by reducing ctrl_load_fraction.
                let total_w = self.upper_element_power_w + self.lower_element_power_w;
                if total_w > 0.0 {
                    let max_fraction = ((max_power_w) / total_w).clamp(0.0, 1.0);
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
}

impl ResistanceWH {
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
        "Resistance Water Heater",
        Box::new(|config| Box::new(ResistanceWH::new(config))),
    );
    registry.register(
        "Electric Resistance Water Heater",
        Box::new(|config| Box::new(ResistanceWH::new(config))),
    );
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(10);
    telemetry.insert(tk::TANK_AVG_TEMP_C, 0.0);
    telemetry.insert(tk::UPPER_ELEMENT_POWER_W, 0.0);
    telemetry.insert(tk::LOWER_ELEMENT_POWER_W, 0.0);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::ELEMENT_KW, 0.0);
    telemetry.insert(tk::ELECTRIC_POWER_W, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::DRAW_FLOW_RATE_KG_S, 0.0);
    telemetry.insert(tk::UNMET_LOAD_W, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::OUTLET_TEMP_C, 0.0);
    telemetry
}

fn telemetry_fields(n_nodes: usize) -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::temp_c(
            tk::TANK_AVG_TEMP_C,
            "Volume-weighted average tank temperature",
        ),
        TelemetryField::power_w(tk::UPPER_ELEMENT_POWER_W, "Upper element electric power"),
        TelemetryField::power_w(tk::LOWER_ELEMENT_POWER_W, "Lower element electric power"),
        TelemetryField::power_kw(tk::ELECTRIC_KW, "Total electric draw"),
        TelemetryField::power_kw(tk::ELEMENT_KW, "Heating element electric power"),
        TelemetryField::power_w(tk::ELECTRIC_POWER_W, "Total electric draw"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::flow_mean(
            tk::DRAW_FLOW_RATE_KG_S,
            hares_types::Unit::KilogramPerSecond,
            "Domestic hot water draw flow rate",
        ),
        TelemetryField::power_w(
            tk::UNMET_LOAD_W,
            "Unmet fixture load when tank below delivery temp",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "0=Off, 1=Heating",
        ),
        TelemetryField::temp_c(
            tk::OUTLET_TEMP_C,
            "Hot water outlet temperature delivered to fixture",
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, GridState, PortDeclaration, PortSlots, ThermalAccumulator,
        WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::{DEFAULT_ELEMENT_POWER_W, ResistanceWH};
    use crate::water_heater::DHW_DEMAND_LOOP;
    use crate::{ElectricResistanceWaterHeaterConfig, Equipment, EquipmentConfig};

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
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn config_from_typed(cfg: ElectricResistanceWaterHeaterConfig) -> EquipmentConfig {
        EquipmentConfig::from_typed("WH".to_string(), "Resistance Water Heater".to_string(), cfg)
            .unwrap()
    }

    /// The capacity channels' full precedence, pinned at the init: the
    /// per-element `element_power_w` (the override channel) wins when it is
    /// set, alone or beside the capacity field; `heating_capacity_w` (the
    /// HPXML capacity channel and the dwelling capacity API's field) is the
    /// live channel the init falls back to when the element channel is
    /// absent; and with both absent the element power is the model's 4,500 W
    /// default, not a zero the tank would heat by.
    #[test]
    fn the_element_channels_precedence_is_element_then_capacity_then_default() {
        let resolved_power = |element: Option<f64>, capacity: Option<f64>| {
            let mut typed = typed_config();
            typed.element_power_w = element;
            typed.heating_capacity_w = capacity;
            let cfg = config_from_typed(typed);
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &env(21.0)).unwrap();
            wh.upper_element_power_w
        };
        assert_eq!(
            resolved_power(Some(4_200.0), Some(5_500.0)),
            4_200.0,
            "the element channel is the override the init prefers"
        );
        assert_eq!(
            resolved_power(Some(4_200.0), None),
            4_200.0,
            "the element channel applies alone"
        );
        assert_eq!(
            resolved_power(None, Some(5_500.0)),
            5_500.0,
            "the capacity channel carries the power when the element channel is absent"
        );
        assert_eq!(
            resolved_power(None, None),
            DEFAULT_ELEMENT_POWER_W,
            "with both channels absent the default stands"
        );
    }

    #[test]
    fn a_failing_schedule_read_fails_the_step_naming_the_equipment() {
        let mut typed = typed_config();
        // The draw source reads a schedule column; the environment carries
        // no schedule payload, so the read fails. The failure must fail the
        // step naming the equipment, not fall back to the configured draw
        // silently.
        typed.draw_flow_rate_source = Some(hares_types::ScheduleSourceConfig::ColumnRef {
            col_idx: 0,
            boundary: hares_types::BoundaryPolicy::Clamp,
        });
        let cfg = config_from_typed(typed);

        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env(21.0)).unwrap();

        let mut p = ports();
        let err = wh
            .step(&env(21.0), Duration::from_secs(60), &mut p)
            .expect_err("a schedule read failure must fail the step");
        let msg = err.to_string();
        assert!(
            msg.contains("WH"),
            "the error must name the equipment: {msg}"
        );
        assert!(
            msg.contains("schedule"),
            "the error must name the schedule read failure: {msg}"
        );
    }

    fn typed_config() -> ElectricResistanceWaterHeaterConfig {
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(52.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(40.0),
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        }
    }

    fn config() -> EquipmentConfig {
        config_from_typed(typed_config())
    }

    #[test]
    fn ports_and_telemetry_contract_match_water_heater_schema() {
        let cfg = config();
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env(21.0)).unwrap();

        assert_eq!(wh.ports().len(), 4);
        assert!(wh.ports().contains(&PortDeclaration::electrical()));
        assert!(wh.ports().contains(&PortDeclaration::thermal(ZoneId(1))));
        assert!(wh.ports().contains(&PortDeclaration::fluid(
            hares_types::LoopId(1),
            hares_types::FluidType::Water,
        )));
        assert!(wh.ports().contains(&PortDeclaration::fluid(
            DHW_DEMAND_LOOP,
            hares_types::FluidType::Water
        )));

        let mut p = ports();
        wh.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(
            wh.telemetry().len(),
            wh.descriptor().telemetry_fields.len(),
            "resistance telemetry map must match declared telemetry schema"
        );
    }

    /// A day of constant tempered draw heats the fixtures' volume from the
    /// mains to the delivery temperature plus the tank's standby loss, within
    /// the deadband's storage drift: the closed form an EnergyPlus
    /// `WaterHeater:Mixed` satisfies under load. This pins the draw reaching
    /// the tank at its normalized volume: the OCHRE reference's tank silently
    /// drops its fixtures' draw column (its schedule builder names it
    /// "Water Fixtures (L/min)" at ochre/utils/schedule.py:47 while the tank
    /// reads "Water Heating (L/min)" at ochre/Models/Water.py:287), and a
    /// tank that lost the draw would sit near the standby floor, about a
    /// tenth of the draw-day energy here.
    #[test]
    fn element_energy_matches_the_draw_enthalpy_closed_form() {
        use hares_physics::constants::CP_LIQUID_WATER_J_KG_K;
        use hares_physics::water_density_kg_m3;

        // The parity week's unit: 50 gal rated (45 gal actual after the
        // electric volume correction), UEF 0.92, 125 F setpoint, ambient 21 C.
        let volume_m3 = 0.170_3;
        let setpoint_c = 51.667_f64;
        let mut typed = typed_config();
        typed.tank_volume_m3 = Some(volume_m3);
        typed.ua_w_per_k = Some(1.325_5);
        typed.setpoint_c = Some(setpoint_c);
        typed.initial_tank_temp_c = Some(setpoint_c);
        typed.element_power_w = Some(5_500.0);
        // 256.06 L/day of tempered fixture draw, the normalized draw volume
        // the parity week's draw schedule integrates to.
        let fixture_draw_kg_s = 2.963_7e-3;
        typed.draw_flow_rate_kg_s = Some(fixture_draw_kg_s);
        let cfg = config_from_typed(typed);

        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env(21.0)).unwrap();

        let dt = Duration::from_secs(60);
        let mut p = ports();
        // One step populates the telemetry; the 24 h integration starts from
        // the initialized tank, not the pre-population zeros.
        wh.step(&env(21.0), dt, &mut p).unwrap();
        let mut electric_j = 0.0_f64;
        let mut standby_j = 0.0_f64;
        let mut draw_l = 0.0_f64;
        let t_start_avg = wh
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("tank avg temp telemetry");
        for _ in 1..(24 * 60) {
            wh.step(&env(21.0), dt, &mut p).unwrap();
            let telem = wh.telemetry();
            electric_j += telem.get(tk::ELECTRIC_POWER_W).unwrap_or(0.0) * dt.as_secs_f64();
            standby_j += telem.get(tk::SKIN_LOSS_W).unwrap_or(0.0) * dt.as_secs_f64();
            draw_l += telem.get(tk::DRAW_FLOW_RATE_KG_S).unwrap_or(0.0) * dt.as_secs_f64()
                / water_density_kg_m3(setpoint_c)
                * 1000.0;
        }
        let t_end_avg = wh.telemetry().get(tk::TANK_AVG_TEMP_C).expect("end temp");
        // Liters to kilograms: 1 L = 1e-3 m3 of water.
        let storage_j = volume_m3 * 1000.0 * CP_LIQUID_WATER_J_KG_K * (t_end_avg - t_start_avg);

        // The delivery enthalpy the TMV guarantees: the drawn volume (liters)
        // heated from the 10 C equipment-default mains to the 40.6 C
        // delivery temperature.
        let mains_c = 10.0_f64;
        let delivery_c = 40.6_f64;
        let draw_enthalpy_j = draw_l
            * 1.0e-3
            * water_density_kg_m3(delivery_c)
            * CP_LIQUID_WATER_J_KG_K
            * (delivery_c - mains_c);
        let expected_j = draw_enthalpy_j + standby_j + storage_j;

        eprintln!("24 h water-heater decomposition:");
        eprintln!("  electric        {} kWh", electric_j / 3.6e6);
        eprintln!("  draw volume     {draw_l} L");
        eprintln!("  draw enthalpy   {} kWh", draw_enthalpy_j / 3.6e6);
        eprintln!("  standby loss    {} kWh", standby_j / 3.6e6);
        eprintln!("  storage change  {} kWh", storage_j / 3.6e6);

        assert!(
            (electric_j - expected_j).abs() / expected_j < 0.02,
            "element energy {:.4} kWh must match draw enthalpy + standby + \
             storage {:.4} kWh (the closed form)",
            electric_j / 3.6e6,
            expected_j / 3.6e6
        );
        // And the draw-day scale: the element energy is an order of magnitude
        // above the standby-only floor a lost draw would leave.
        assert!(
            electric_j > 5.0 * standby_j,
            "element energy {:.3} kWh must dominate the standby floor {:.3} kWh: \
             the fixtures' draw must reach the tank",
            electric_j / 3.6e6,
            standby_j / 3.6e6
        );
    }

    /// Reactive-power contract for the resistive element family:
    /// class pf = 1.0 → Q is exactly Some(0.0) while drawing power, the
    /// REACTIVE capability is declared, and port/CoreOutput/telemetry agree.
    #[test]
    fn reactive_power_is_some_zero_for_resistive_element() {
        // Production class name resolves the Electric Resistance WH row.
        let config = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Electric Resistance Water Heater".to_string(),
            typed_config(),
        )
        .unwrap();
        let mut eq = ResistanceWH::new(config.clone());
        let env = env(21.0);
        eq.init(&config, &env).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "resistance WH must declare REACTIVE"
        );
        assert_eq!(eq.zip.pf, 1.0, "class default pf must be unity");

        let mut ports = ports();
        // Tank starts at 40°C with setpoint 52°C: elements heat during step().
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.electrical.load_power_w > 0.0,
            "cold tank must draw element power"
        );
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
        assert_eq!(eq.core_output().flows.reactive_power_var, Some(0.0));
        assert_eq!(eq.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("core contract must hold with REACTIVE declared");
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

    #[test]
    fn draw_volume_uses_the_post_step_tank_density() {
        let mut typed = typed_config();
        typed.setpoint_c = Some(40.0);
        typed.initial_tank_temp_c = Some(52.0);
        typed.draw_flow_rate_kg_s = Some(0.1);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        eq.step(&env(21.0), Duration::from_secs(60), &mut ports())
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
        let mut eq = ResistanceWH::new(config.clone());
        let mut env = env(21.0);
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

    /// F1's witness: the element's draw evaluates its class row (pure
    /// impedance, P = V²/R) at the ACTUAL bus voltage, and the tank's heat
    /// follows the scaled draw. At the parent the element drew its rated
    /// watts bitwise at 1.0 and 0.5 pu (110.348223229 W on the brownout
    /// round's midnight probe) while the ZIP table scored the row pure
    /// impedance: the pin is the defect. The corrected element draws a
    /// quarter of its rated watts at half voltage, and the tank's stored
    /// energy rises by less (the heat follows the draw).
    #[test]
    fn element_draw_evaluates_its_impedance_row_at_the_actual_voltage() {
        let typed = typed_config();
        let mut cfg = config_from_typed(typed);
        cfg.ochre_class = "Electric Resistance Water Heater".to_string();

        let step_once = |voltage_pu: f64| -> (f64, f64) {
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &env(21.0)).unwrap();
            let stored_before = wh.stored_energy_j().expect("tank stored energy");
            let mut env_sag = env(21.0);
            env_sag.grid.voltage_pu = voltage_pu;
            let mut p = ports();
            wh.step(&env_sag, Duration::from_secs(60), &mut p).unwrap();
            let draw = p.electrical.load_power_w;
            let stored_after = wh.stored_energy_j().expect("tank stored energy");
            (draw, stored_after - stored_before)
        };

        let (draw_nominal, stored_rise_nominal) = step_once(1.0);
        let (draw_half, stored_rise_half) = step_once(0.5);
        assert!(
            draw_nominal > 0.0,
            "fixture: the cold tank must fire the element"
        );
        // P = V²/R through the pure-impedance row: exactly a quarter of
        // the watts at half voltage.
        let expected_half = draw_nominal * 0.25;
        assert_eq!(
            draw_half.to_bits(),
            expected_half.to_bits(),
            "the element at 0.5 pu must draw rated × 0.25 ({expected_half} W), \
             got {draw_half} W (the pinned constant-power draw)"
        );
        // The tank's heat follows the scaled draw: a strictly smaller
        // stored-energy rise, bounded by the quarter-power physics plus the
        // (voltage-invariant) jacket loss.
        assert!(
            stored_rise_half < stored_rise_nominal,
            "the tank must heat less at 0.5 pu: {stored_rise_half} J vs \
             {stored_rise_nominal} J"
        );
        assert!(
            stored_rise_half > 0.0,
            "a quarter-voltage element still heats the tank: {stored_rise_half} J"
        );
    }

    /// Grid outage: elements have no supply power, so no electrical heat may
    /// enter the tank while the meter reads zero. The tank must evolve
    /// bit-identically to a twin whose elements are forced Off, and heating
    /// must resume once the grid is restored.
    #[test]
    fn grid_outage_blocks_element_heat_and_recovers_after_restoration() {
        let cfg = config();
        let base_env = env(21.0);
        let mut wh_outage = ResistanceWH::new(cfg.clone());
        wh_outage.init(&cfg, &base_env).unwrap();
        let mut wh_off = ResistanceWH::new(cfg.clone());
        wh_off.init(&cfg, &base_env).unwrap();
        wh_off
            .apply_control_unchecked(&ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Off,
            })
            .unwrap();

        let mut env_outage = env(21.0);
        env_outage.grid.voltage_pu = 0.0;
        for step in 0..30 {
            let mut p_outage = ports();
            let mut p_off = ports();
            wh_outage
                .step(&env_outage, Duration::from_secs(60), &mut p_outage)
                .unwrap();
            wh_off
                .step(&base_env, Duration::from_secs(60), &mut p_off)
                .unwrap();
            assert_eq!(
                p_outage.electrical.load_power_w, 0.0,
                "step {step}: no electric draw during outage"
            );
            assert_eq!(
                wh_outage.telemetry().get(tk::UPPER_ELEMENT_POWER_W),
                Some(0.0)
            );
            assert_eq!(
                wh_outage.telemetry().get(tk::LOWER_ELEMENT_POWER_W),
                Some(0.0)
            );
            for (a, b) in wh_outage
                .tank
                .node_temps()
                .iter()
                .zip(wh_off.tank.node_temps())
            {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "step {step}: outage tank must evolve exactly like a forced-off tank"
                );
            }
        }

        // Restoration: tank is below setpoint, elements fire again.
        let mut p = ports();
        wh_outage
            .step(&base_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert!(
            p.electrical.load_power_w > 0.0,
            "heating must resume after grid restoration"
        );
    }

    /// One-step energy balance: with a zero draw and the ambient pinned to
    /// the tank temperature (no standby loss at step start), the tank energy
    /// gain must equal the metered electric energy input.
    #[test]
    fn tank_energy_gain_equals_metered_electric_energy() {
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(40.0);
        let cfg = config_from_typed(typed);
        let e = env(40.0);
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &e).unwrap();

        let pre: Vec<f64> = wh.tank.node_temps().to_vec();
        let volumes: Vec<f64> = wh.tank.node_volumes_m3().to_vec();
        let mut p = ports();
        let dt_s = 60.0;
        wh.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let electric_j = p.electrical.load_power_w * dt_s;
        assert!(electric_j > 0.0, "elements must fire below setpoint");
        // Mirror the tank's injection accounting: density at the pre-injection
        // node temperature (uniform tank at ambient ⇒ conduction/standby are
        // exactly zero this step).
        let gained_j: f64 = wh
            .tank
            .node_temps()
            .iter()
            .zip(&pre)
            .zip(&volumes)
            .map(|((post, pre), vol)| {
                hares_physics::water_density_kg_m3(*pre)
                    * vol
                    * hares_physics::constants::CP_LIQUID_WATER_J_KG_K
                    * (post - pre)
            })
            .sum();
        assert!(
            (gained_j - electric_j).abs() <= 1e-6 * electric_j,
            "tank energy gain {gained_j} J must equal electric input {electric_j} J"
        );
    }

    #[test]
    fn upper_element_has_priority_when_tank_is_cold() {
        let mut eq = ResistanceWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();

        assert!(eq.telemetry().get(tk::UPPER_ELEMENT_POWER_W).unwrap_or(0.0) > 0.0);
        assert_eq!(
            eq.telemetry()
                .get(tk::LOWER_ELEMENT_POWER_W)
                .unwrap_or(-1.0),
            0.0
        );
    }

    #[test]
    fn lower_element_runs_after_upper_is_satisfied() {
        let mut eq = ResistanceWH::new(config());
        let cfg = config();
        eq.init(&cfg, &env(21.0)).unwrap();

        eq.tank
            .heat_node(eq.upper_node, 200_000.0, Duration::from_secs(120))
            .unwrap();

        let mode = eq.update_control(&env(21.0));
        assert_eq!(mode, hares_types::OperatingMode::Heating);
        assert!(!eq.upper_element_on);
        assert!(eq.lower_element_on);
    }

    /// Out-of-domain control values must be rejected, not silently clamped
    /// or accepted, on the unchecked path (see the test body for the class).
    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        // The arm silently clamps an out-of-domain LoadFraction into [0, 1]
        // and accepts any finite setpoint — the DutyCycle arm in this same
        // file rejects out-of-domain values, and the central validator
        // rejects both signals on the checked path, so the same garbage must
        // not silently become a different constraint here.
        let mut eq = ResistanceWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        for bad in [5.0, -0.5, f64::NAN] {
            let err = eq
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }

        for bad_setpoint in [5000.0, f64::NAN] {
            let err = eq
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

    #[test]
    fn thermal_setpoint_band_follows_the_shared_contract() {
        let mut eq = ResistanceWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();
        super::super::assert_tank_thermostat_contract(
            &mut eq,
            |e| (e.setpoint_c, e.deadband_c),
            |e, db| e.deadband_c = db,
        );
    }

    fn resolved_setpoint_c(wh: &ResistanceWH) -> f64 {
        wh.resolved_parameters()
            .iter()
            .find(|p| p.name == "setpoint_c")
            .map(|p| p.value)
            .expect("setpoint_c is a resolved parameter")
    }

    /// Under a setpoint ramp the release returns the target to the
    /// configured setpoint at once, and each `step` ramps the setpoint back
    /// toward it by exactly one dt-scaled step.
    #[test]
    fn a_release_ramps_the_setpoint_back_to_the_configured_one() {
        let mut typed = typed_config();
        typed.max_setpoint_ramp_rate_c_per_min = Some(1.0);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        let env = env(21.0);
        eq.init(&cfg, &env).unwrap();
        let configured = eq.setpoint_c;
        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(configured + 5.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        let mut p = ports();
        for _ in 0..3 {
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        }
        assert_eq!(resolved_setpoint_c(&eq), configured + 3.0);

        eq.apply_signal(&ControlSignal::thermal_release()).unwrap();
        assert_eq!(eq.target_setpoint_c, configured);
        assert_eq!(
            resolved_setpoint_c(&eq),
            configured + 3.0,
            "the release moves the target at once; the setpoint ramps, it does not jump"
        );
        for _ in 0..3 {
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        }
        assert_eq!(resolved_setpoint_c(&eq), configured);
    }

    /// Repeated `update_control` calls preview the ramped setpoint the
    /// upcoming step commits without moving the committed setpoint. The
    /// preview must decide the thermostat against the ramped setpoint, so a
    /// ramp that crosses the deadband reports Heating before the commit.
    #[test]
    fn update_control_previews_the_ramp_without_committing_the_setpoint() {
        let mut typed = typed_config();
        typed.setpoint_c = Some(52.0);
        typed.initial_tank_temp_c = Some(53.0);
        typed.max_setpoint_ramp_rate_c_per_min = Some(6.0);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        let env = env(21.0);
        eq.init(&cfg, &env).unwrap();

        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(70.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();

        // The committed setpoint stays 52; the preview ramps it to 58, and
        // the 53 C tank is below 58, so the thermostat calls for heat even
        // though it sits above the committed 52 C.
        for _ in 0..5 {
            assert_eq!(
                eq.update_control(&env),
                hares_types::OperatingMode::Heating,
                "the preview must evaluate the ramped setpoint, not the committed one"
            );
            assert_eq!(resolved_setpoint_c(&eq), 52.0);
        }

        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(
            resolved_setpoint_c(&eq),
            58.0,
            "the step commits exactly one 6 C ramp step"
        );
        assert_eq!(
            eq.telemetry().get(tk::OPERATING_MODE),
            Some(1.0),
            "the committed step must agree with the previewed Heating mode"
        );
    }

    /// A tank that overshot the committed setpoint but is still below the
    /// ramped preview setpoint must keep its element on: evaluating the
    /// stale committed setpoint would shut it off mid-ramp.
    #[test]
    fn ramp_preview_keeps_a_mid_ramp_element_on_when_the_tank_overshoots_the_prior_setpoint() {
        let mut typed = typed_config();
        typed.setpoint_c = Some(52.0);
        typed.initial_tank_temp_c = Some(53.0);
        typed.max_setpoint_ramp_rate_c_per_min = Some(6.0);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        let env = env(21.0);
        eq.init(&cfg, &env).unwrap();
        // The element is already firing from the prior step.
        eq.upper_element_on = true;

        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(70.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();

        assert_eq!(
            eq.update_control(&env),
            hares_types::OperatingMode::Heating,
            "53 C is above the committed 52 C but below the ramped 58 C preview"
        );
        assert!(
            eq.upper_element_on,
            "the element must stay on through the ramp"
        );
    }

    /// A target reversal between two `update_control` passes previews from
    /// the same committed setpoint: the first pass must not advance state
    /// the second pass reads.
    #[test]
    fn ramp_target_reversal_previews_from_the_committed_setpoint() {
        let mut typed = typed_config();
        typed.setpoint_c = Some(52.0);
        typed.initial_tank_temp_c = Some(49.0);
        typed.max_setpoint_ramp_rate_c_per_min = Some(6.0);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        let env = env(21.0);
        eq.init(&cfg, &env).unwrap();

        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(70.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        eq.update_control(&env);
        assert_eq!(resolved_setpoint_c(&eq), 52.0);

        // Reverse the target before the step commits: the reversal ramps
        // down from the committed 52 C (toward 40), not from the previewed
        // 58 C, which would land at 52 C after one 6 C step.
        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(40.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            hares_types::OperatingMode::Off,
            "49 C is above the correct 46 C preview but below a stale 52 C preview"
        );
        assert_eq!(resolved_setpoint_c(&eq), 52.0);

        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(
            resolved_setpoint_c(&eq),
            46.0,
            "the reversal must ramp from the committed 52 C, not the previewed 58 C"
        );
    }

    #[test]
    fn state_round_trip_restores_tank_and_control_state() {
        let mut eq = ResistanceWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.4,
            period_s: None,
            component: None,
        })
        .unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = ResistanceWH::new(config());
        restored.init(&config(), &env(21.0)).unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(restored.duty_cycle, eq.duty_cycle);
        assert_eq!(restored.upper_element_on, eq.upper_element_on);
        assert_eq!(restored.lower_element_on, eq.lower_element_on);
        assert_eq!(restored.tank.node_temps(), eq.tank.node_temps());
    }

    /// Checkpoint round-trip: REACTIVE_POWER_KVAR telemetry must survive
    /// save_state/load_state exactly (bit-for-bit), mirroring the persistence
    /// of ELECTRIC_KW and other per-step telemetry.
    #[test]
    fn state_round_trip_preserves_reactive_power_var() {
        let mut eq = ResistanceWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        let pre_save = eq
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("REACTIVE_POWER_KVAR telemetry present");

        let state = eq.save_state().unwrap();

        let mut restored = ResistanceWH::new(config());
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

    #[test]
    fn default_deadband_matches_ochre_when_not_configured() {
        let mut typed = typed_config();
        typed.deadband_c = None;
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        assert!(
            (eq.deadband_c - 5.555_555_556).abs() < 1e-9,
            "expected default deadband to be 5.555555556°C, got {}",
            eq.deadband_c
        );
    }

    #[test]
    fn explicit_deadband_override_is_applied() {
        let mut typed = typed_config();
        typed.deadband_c = Some(3.0);
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        assert_eq!(eq.deadband_c, 3.0);
    }

    // --- Regression tests for bug fixes ---

    /// For a 12-node tank with n_nodes >= 3, the lower thermostat must read the
    /// average of lower_node and lower_node-1, not just lower_node alone.
    #[test]
    fn lower_thermostat_averages_two_bottom_nodes_for_large_tanks() {
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(40.0);
        typed.tank_nodes = Some(12);
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        let n = eq.tank.n_nodes();
        assert!(n >= 3, "Tank must have at least 3 nodes for this test");

        // Force the bottom node to be cold (below deadband) but the node above it hot.
        // The average should be above setpoint - deadband, so lower element stays off.
        let lower = eq.lower_node;
        let above = lower - 1;
        // Heat the node directly above lower_node well above setpoint.
        eq.tank
            .heat_node(above, 500_000.0, Duration::from_secs(120))
            .unwrap();
        // Now lower_node is still at ~40°C (below setpoint-deadband=50), but above is hot.
        // Sensor average = (40 + hot) / 2. If hot is >60, average > 50, lower element stays off.

        let lower_sensor = eq.lower_sensor_temp();
        let node_temps = eq.tank.node_temps();
        let expected_avg = (node_temps[lower] + node_temps[above]) * 0.5;
        assert!(
            (lower_sensor - expected_avg).abs() < 1e-9,
            "lower_sensor_temp() should average lower_node ({:.2}) and above ({:.2}), \
             got {lower_sensor:.2}, expected {expected_avg:.2}",
            node_temps[lower],
            node_temps[above]
        );

        // For a 2-node or 1-node tank, it should use only the lower_node directly.
        let mut typed_small = typed_config();
        typed_small.initial_tank_temp_c = Some(40.0);
        typed_small.tank_nodes = Some(2);
        let cfg2 = config_from_typed(typed_small);
        let mut eq2 = ResistanceWH::new(cfg2.clone());
        eq2.init(&cfg2, &env(21.0)).unwrap();
        let single_sensor = eq2.lower_sensor_temp();
        assert_eq!(
            single_sensor,
            eq2.tank.node_temps()[eq2.lower_node],
            "2-node tank should use lower_node directly without averaging"
        );
    }

    // --- DR and control signal tests ---
    //
    // DR Moderate: setpoint offset = -3°C. Tank at 49°C with setpoint 52°C -- normally
    // calling for heat (49 < 52 - 2 = 50). After Moderate, effective setpoint = 49°C; tank at
    // 49°C is not below 49 - 2 = 47, so no call from Off state.
    #[test]
    fn wh_dr_moderate_reduces_setpoint() {
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(49.0);
        let cfg = config_from_typed(typed);
        let e = env(21.0);

        // Baseline: tank at 49°C < setpoint - deadband = 50°C → heating from Off.
        let mut eq_base = ResistanceWH::new(cfg.clone());
        eq_base.init(&cfg, &e).unwrap();
        let mode_base = eq_base.update_control(&e);
        assert!(
            matches!(mode_base, hares_types::OperatingMode::Heating),
            "baseline must be heating; got {mode_base:?}"
        );

        // DR Moderate: effective setpoint = 52 + (-3) = 49°C.
        // From Off: fires if tank < 49 - 2 = 47. Tank at 49°C → no call.
        let mut eq_dr = ResistanceWH::new(cfg.clone());
        eq_dr.init(&cfg, &e).unwrap();
        eq_dr
            .apply_control(&ControlSignal::DemandResponse {
                level: hares_types::DRLevel::Moderate,
                duration_s: None,
            })
            .unwrap();
        let mode_dr = eq_dr.update_control(&e);
        assert_eq!(
            mode_dr,
            hares_types::OperatingMode::Off,
            "DR Moderate must suppress heating by reducing effective setpoint; got {mode_dr:?}"
        );
    }

    // DR Critical: setpoint offset = -10°C, dr_load_fraction = 0.5.
    // Start with tank well below setpoint so heating is still active, but power is halved.
    #[test]
    fn wh_dr_critical_reduces_setpoint_and_load() {
        // Tank at 40°C, setpoint=52, deadband=2; Critical offset=-10 → effective_sp=42.
        // 40 < 42-2=40 is the hysteresis boundary -- tank at 40°C is at the deadband edge.
        // Use 38°C so it is clearly below 42-2=40 to ensure heating still fires.
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(38.0);
        let cfg = config_from_typed(typed);

        let e = env(21.0);

        // Baseline: full element power without DR.
        let mut eq_base = ResistanceWH::new(cfg.clone());
        eq_base.init(&cfg, &e).unwrap();
        let mut p_base = ports();
        eq_base
            .step(&e, Duration::from_secs(60), &mut p_base)
            .unwrap();
        let w_base = eq_base.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        // DR Critical: dr_load_fraction=0.5 → power halved.
        let mut eq_dr = ResistanceWH::new(cfg.clone());
        eq_dr.init(&cfg, &e).unwrap();
        eq_dr
            .apply_control(&ControlSignal::DemandResponse {
                level: hares_types::DRLevel::Critical,
                duration_s: None,
            })
            .unwrap();
        let mut p_dr = ports();
        eq_dr.step(&e, Duration::from_secs(60), &mut p_dr).unwrap();
        let w_dr = eq_dr.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);

        assert!(w_base > 0.0, "baseline must draw power");
        assert!(
            w_dr > 0.0,
            "DR Critical must not completely shed (tank is heating)"
        );
        let ratio = w_dr / w_base;
        assert!(
            (ratio - 0.5).abs() < 0.05,
            "DR Critical load_fraction=0.5 must halve element power; ratio={ratio:.3}"
        );
    }

    /// The DR duration is a timestep's clock, not a control pass's: the
    /// thermal pipeline runs `update_control` twice per step (Step 1c
    /// ahead of the solver feedback, Step 2a after the control dispatch),
    /// so a countdown that lives there burns two timesteps of the event
    /// per step. A 4-step (240 s at 60 s) GridEmergency must shed the
    /// four steps its duration names, and the step after must recover.
    #[test]
    fn dr_duration_advances_once_per_timestep_not_per_control_pass() {
        let cfg = config();
        let e = env(21.0);
        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // Tank at 40 C against a 52 C setpoint: the element would fire
        // every step were the event not in force.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: hares_types::DRLevel::GridEmergency,
            duration_s: Some(240.0),
        })
        .unwrap();

        for step in 0..4 {
            eq.update_control(&e);
            eq.update_control(&e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
            let w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(f64::NAN);
            assert_eq!(
                w, 0.0,
                "step {step}: the event's four named steps must all shed the \
                 element, got {w} W"
            );
        }

        // The timestep after the event: the four named steps are exactly
        // the four shed.
        eq.update_control(&e);
        eq.update_control(&e);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        let w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(
            w > 0.0,
            "the event is over: the 40 C tank must call and the element fire, \
             got {w} W"
        );
    }

    /// When the upper node temperature exceeds max_tank_temp_c, both elements
    /// must be forced off regardless of thermostat call.
    #[test]
    fn max_tank_temp_safety_forces_off_for_resistance_wh() {
        let mut typed = typed_config();
        typed.max_tank_temp_c = Some(60.0);
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        // Manually set the tank temperature above the max to trigger the safety cutout.
        eq.tank.node_temps_mut().fill(65.0);

        let mode = eq.update_control(&env(21.0));
        assert_eq!(
            mode,
            hares_types::OperatingMode::Off,
            "Expected Off when tank exceeds max_tank_temp_c"
        );
        assert!(!eq.upper_element_on);
        assert!(!eq.lower_element_on);
    }

    /// The freeze protection: an unavailable period zeroing the
    /// `water_heater` row (a `Power Outage`) holds the step's control
    /// setpoint at 2 C, not off: a tank the period catches below the
    /// freeze setpoint fires (standby losses continue), and a warm tank
    /// never fires through the period.
    #[test]
    fn unavailable_period_holds_the_water_heater_at_2c() {
        let mut outage = env(21.0);
        outage.unavailable_periods.power_outage = true;

        // A tank below the freeze setpoint: the element fires at the 2 C
        // control setpoint, where a forced off would leave it cold.
        let cold_cfg = config_from_typed(ElectricResistanceWaterHeaterConfig {
            initial_tank_temp_c: Some(-5.0),
            ..typed_config()
        });
        let mut cold = ResistanceWH::new(cold_cfg.clone());
        cold.init(&cold_cfg, &env(21.0)).expect("init");
        assert_eq!(cold.effective_setpoint_c(&outage), 2.0);
        assert_eq!(
            cold.update_control(&outage),
            hares_types::OperatingMode::Heating
        );
        // Without the period the same tank's control setpoint is the
        // configured one.
        assert_eq!(cold.effective_setpoint_c(&env(21.0)), 52.0);

        // A warm tank never fires through the period: the 2 C control
        // setpoint is below the tank.
        let warm_cfg = config_from_typed(typed_config());
        let mut warm = ResistanceWH::new(warm_cfg.clone());
        warm.init(&warm_cfg, &env(21.0)).expect("init");
        assert_eq!(
            warm.update_control(&outage),
            hares_types::OperatingMode::Off
        );
    }

    /// A non-finite reading at any node trips the same high-limit cutout as
    /// an over-temperature reading, even when every other node is below the
    /// limit.
    #[test]
    fn max_tank_temp_safety_trips_on_any_non_finite_node() {
        let mut typed = typed_config();
        typed.max_tank_temp_c = Some(60.0);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        eq.upper_element_on = true;
        eq.tank.node_temps_mut()[0] = f64::NAN;

        assert_eq!(
            eq.update_control(&env(21.0)),
            hares_types::OperatingMode::Off,
            "a NaN beside numeric nodes must trip the high-limit cutout"
        );
        assert!(!eq.upper_element_on && !eq.lower_element_on);
    }

    /// Stratified tank: lower node exceeds max_tank_temp_c but upper node is cool.
    /// Safety cutout must still trigger (checks max of all nodes).
    #[test]
    fn max_tank_temp_safety_triggers_on_stratified_hot_bottom() {
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(30.0);
        typed.max_tank_temp_c = Some(55.0);
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        let n = eq.tank.node_temps().len();
        eq.tank.node_temps_mut()[0] = 30.0;
        eq.tank.node_temps_mut()[n - 1] = 60.0;

        let mode = eq.update_control(&env(21.0));
        assert_eq!(
            mode,
            hares_types::OperatingMode::Off,
            "Safety cutout must trigger when ANY node exceeds max_tank_temp_c"
        );
        assert!(!eq.upper_element_on);
        assert!(!eq.lower_element_on);
    }

    /// Stratified tank where all nodes are below max_tank_temp_c.
    /// Safety cutout must NOT fire; element must be allowed to operate.
    #[test]
    fn safety_cutout_does_not_fire_when_all_nodes_below_limit() {
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(30.0);
        typed.max_tank_temp_c = Some(55.0);
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        // Hottest node below limit; upper node cold so thermostat calls for heat.
        let n = eq.tank.node_temps().len();
        eq.tank.node_temps_mut()[0] = 30.0;
        eq.tank.node_temps_mut()[n - 1] = 54.0;

        let mode = eq.update_control(&env(21.0));
        assert_ne!(
            mode,
            hares_types::OperatingMode::Off,
            "Elements must be allowed to fire when all nodes are below max_tank_temp_c"
        );
    }

    /// Tank at 50°C in a 20°C zone with explicit UA=5 W/K should produce a
    /// positive jacket loss in the thermal port after one step.
    ///
    /// The tank model conserves the configured `ua_w_per_k` exactly, so the
    /// expected loss is ~5.0 × (50 - 20) = 150 W (the Euler step cools the tank
    /// marginally, so the post-step loss lands a hair below 150 W).
    #[test]
    fn jacket_loss_appears_in_thermal_port_when_tank_above_zone_temp() {
        use hares_types::ThermalCategory;

        let mut typed = typed_config();
        // Hold the tank at its setpoint so the elements stay off and the
        // thermal port carries only the jacket loss.
        typed.setpoint_c = Some(50.0);
        typed.initial_tank_temp_c = Some(50.0);
        typed.ua_w_per_k = Some(5.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = config_from_typed(typed);

        let zone_temp_c = 20.0;
        let e = env(zone_temp_c);
        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        // Thermal port must carry a positive JacketLoss sensible gain.
        let jacket = p.thermal[0].sensible_for_category(ThermalCategory::JacketLoss);
        assert!(
            jacket > 0.0,
            "expected positive jacket loss in thermal port, got {jacket}"
        );

        // Telemetry must agree with the port.
        let telem = eq.telemetry().get(tk::SKIN_LOSS_W).unwrap_or(0.0);
        assert!(
            (jacket - telem).abs() < 1e-9,
            "thermal port jacket ({jacket:.3} W) must match telemetry skin_loss_w ({telem:.3} W)"
        );

        // The whole-tank conductance is the configured UA, so the jacket loss
        // is ~5 W/K × 30 K = 150 W, not the pre-fix ~180 W from the added
        // end-cap UA. The Euler step cools the tank marginally, so allow a
        // fraction of a watt.
        assert!(
            (jacket - 150.0).abs() < 0.5,
            "jacket loss {jacket:.2} W must match conserved UA x ΔT = 150 W"
        );
    }

    /// M4: LoadFraction must not corrupt dr_load_fraction.
    ///
    /// After applying DR Critical (dr_load_fraction = 0.5), sending a
    /// LoadFraction(0.5) must leave dr_load_fraction at 0.5 (not 0.25).
    /// The effective load reduction is expressed through ctrl_load_fraction,
    /// which is separate from the persistent DR state.
    #[test]
    fn load_fraction_does_not_corrupt_dr_state() {
        use hares_types::{ControlSignal, DRLevel};

        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(38.0);
        let cfg = config_from_typed(typed);
        let e = env(21.0);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Step 1: apply DR Critical → dr_load_fraction = 0.5.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: None,
        })
        .unwrap();
        assert_eq!(
            eq.dr_load_fraction, 0.5,
            "DR Critical must set dr_load_fraction to 0.5"
        );

        // Step 2: apply LoadFraction(0.5) → must set ctrl_load_fraction, NOT touch dr_load_fraction.
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.5 })
            .unwrap();
        assert_eq!(
            eq.dr_load_fraction, 0.5,
            "LoadFraction must not corrupt dr_load_fraction (was 0.5, must remain 0.5, not 0.25)"
        );
        assert!(
            (eq.ctrl_load_fraction - 0.5).abs() < 1e-9,
            "ctrl_load_fraction must be 0.5 after LoadFraction(0.5); got {}",
            eq.ctrl_load_fraction
        );

        // Step 3: step -- effective load = duty_cycle(1.0) * dr_load_fraction(0.5) * ctrl_load_fraction(0.5) = 0.25.
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        // Baseline: full power.
        let mut eq_base = ResistanceWH::new(cfg.clone());
        eq_base.init(&cfg, &e).unwrap();
        let mut p_base = ports();
        eq_base
            .step(&e, Duration::from_secs(60), &mut p_base)
            .unwrap();

        let w_compound = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let w_base = eq_base.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        assert!(w_base > 0.0, "baseline must draw power");
        let ratio = w_compound / w_base;
        assert!(
            (ratio - 0.25).abs() < 0.05,
            "effective load with dr=0.5 and ctrl=0.5 must be 25% of baseline; ratio={ratio:.3}"
        );
    }

    /// A jacket R-value applied at init must reduce the effective tank UA so
    /// that the standby skin loss after one step is strictly lower than without
    /// the jacket.
    ///
    /// No draw is configured and the initial tank temp is above setpoint so
    /// elements never fire, isolating the standby-loss signal.
    #[test]
    fn jacket_r_value_reduces_standby_skin_loss() {
        let make_cfg = |jacket: Option<f64>| {
            config_from_typed(ElectricResistanceWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: Some(3.0),
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: Some(300.0),
                initial_tank_temp_c: Some(55.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                element_power_w: None,
                max_setpoint_ramp_rate_c_per_min: None,
                element_priority_mode: None,
                jacket_r_value_m2_k_w: jacket,
                max_combined_power_w: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                branch_circuit: None,
            })
        };

        let e = env(20.0);

        let cfg_no_jacket = make_cfg(None);
        let mut wh_no_jacket = ResistanceWH::new(cfg_no_jacket.clone());
        wh_no_jacket.init(&cfg_no_jacket, &e).unwrap();
        let mut p1 = ports();
        wh_no_jacket
            .step(&e, Duration::from_secs(60), &mut p1)
            .unwrap();
        let loss_no_jacket = wh_no_jacket.telemetry().get(tk::SKIN_LOSS_W).unwrap_or(0.0);

        // jacket_r_value_m2_k_w = 1.761 m²·K/W ≈ 10 hr·ft²·°F/BTU -- a
        // substantial insulation blanket that should cut losses measurably.
        let cfg_with_jacket = make_cfg(Some(1.761_101_84));
        let mut wh_with_jacket = ResistanceWH::new(cfg_with_jacket.clone());
        wh_with_jacket.init(&cfg_with_jacket, &e).unwrap();
        let mut p2 = ports();
        wh_with_jacket
            .step(&e, Duration::from_secs(60), &mut p2)
            .unwrap();
        let loss_with_jacket = wh_with_jacket
            .telemetry()
            .get(tk::SKIN_LOSS_W)
            .unwrap_or(0.0);

        assert!(
            loss_no_jacket > 0.0,
            "expected positive skin loss without jacket, got {loss_no_jacket}"
        );
        assert!(
            loss_with_jacket < loss_no_jacket,
            "jacket insulation must reduce standby skin loss: \
             with_jacket={loss_with_jacket:.4} W must be < no_jacket={loss_no_jacket:.4} W"
        );
    }

    /// The configured jacket reaches the resistance tank as the
    /// OpenStudio-HPXML side-wall conductance: with a fixed geometry and a
    /// base UA low enough that the high-EF cap does not bind, the resolved
    /// `ua_w_k` equals the independent side-wall subtraction oracle and the
    /// per-node conductances sum back to it.
    #[test]
    fn jacket_r_value_reaches_the_tank_as_openstudio_side_wall_ua() {
        let ua_base = 4.0_f64;
        let volume_m3 = 0.2_f64;
        let height_m = 1.0_f64;
        let jacket_r_m2_k_w = hares_physics::units::r_value_ip_to_si(10.0);

        let build = |jacket: Option<f64>| {
            let mut typed = typed_config();
            typed.tank_volume_m3 = Some(volume_m3);
            typed.tank_height_m = Some(height_m);
            typed.ua_w_per_k = Some(ua_base);
            typed.jacket_r_value_m2_k_w = jacket;
            let cfg = config_from_typed(typed);
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &env(21.0)).unwrap();
            wh
        };
        let resolved_ua = |wh: &ResistanceWH| {
            wh.resolved_parameters()
                .iter()
                .find(|p| p.name == "ua_w_k")
                .expect("the resistance tank reports ua_w_k")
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
            "the resistance tank jacket must match the OpenStudio-HPXML side-wall oracle \
             {expected}, got {ua}"
        );
        let sum: f64 = jacketed.tank.ua_per_node().iter().sum();
        assert!(
            (sum - ua).abs() <= 1e-12 * ua.abs().max(1.0),
            "the per-node UAs must sum to the resolved ua_w_k: sum={sum}, ua_w_k={ua}"
        );
    }

    /// A target reversal back to the committed setpoint must not inherit an
    /// element-on state created only by the first preview. Between the
    /// committed setpoint's deadband floor and setpoint, an off heater stays
    /// off; treating the discarded preview as prior hysteresis state would
    /// incorrectly heat without any net setpoint command.
    #[test]
    fn ramp_target_reversal_does_not_commit_preview_hysteresis() {
        let mut typed = typed_config();
        typed.setpoint_c = Some(52.0);
        typed.deadband_c = Some(5.0);
        typed.initial_tank_temp_c = Some(50.0);
        typed.max_setpoint_ramp_rate_c_per_min = Some(6.0);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        let env = env(21.0);
        eq.init(&cfg, &env).unwrap();
        assert!(!eq.upper_element_on && !eq.lower_element_on);

        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(70.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            hares_types::OperatingMode::Heating,
            "the 58 C preview calls for heat at 50 C"
        );

        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(52.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            hares_types::OperatingMode::Off,
            "50 C is above the off thermostat's 47 C floor at the original 52 C setpoint"
        );

        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(resolved_setpoint_c(&eq), 52.0);
        assert_eq!(
            eq.telemetry().get(tk::ELECTRIC_POWER_W),
            Some(0.0),
            "a discarded preview must not energize the elements"
        );
    }

    /// Under a configured setpoint ramp, early returns during `update_control`
    /// previews (high-limit safety cutout and grid outage) must not leak
    /// cleared element flags or an advanced setpoint into the committed
    /// `step()`.
    #[test]
    fn ramp_preview_cutout_and_outage_do_not_leak_into_committed_step() {
        // Place the tank strictly inside the ramped hysteresis band (49..54 C)
        // with the upper element already firing from the prior step: if a
        // preview clears `upper_element_on` without restoring it, the later
        // energized normal pass will fall below the off-to-on threshold (49 C)
        // and shut off instead of continuing to heat.
        let build_firing_ramped_wh = || {
            let mut typed = typed_config();
            typed.setpoint_c = Some(52.0);
            typed.deadband_c = Some(5.0);
            typed.max_tank_temp_c = Some(60.0);
            typed.initial_tank_temp_c = Some(50.0);
            typed.max_setpoint_ramp_rate_c_per_min = Some(2.0);
            let cfg = config_from_typed(typed);
            let mut eq = ResistanceWH::new(cfg.clone());
            eq.init(&cfg, &env(21.0)).unwrap();
            eq.upper_element_on = true;
            eq.apply_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(60.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            })
            .unwrap();
            eq
        };

        let normal_env = env(21.0);

        // Case 1: high-limit safety cutout tripped during a preview pass.
        let mut eq_cutout = build_firing_ramped_wh();
        eq_cutout.set_max_tank_temp_c(45.0);
        assert_eq!(
            eq_cutout.update_control(&normal_env),
            hares_types::OperatingMode::Off,
            "the 50 C tank exceeds the 45 C high-limit cutout during preview"
        );
        assert_eq!(resolved_setpoint_c(&eq_cutout), 52.0);
        assert!(
            eq_cutout.upper_element_on,
            "a cutout preview must restore the prior element hysteresis flag"
        );

        eq_cutout.set_max_tank_temp_c(60.0);
        assert_eq!(
            eq_cutout.update_control(&normal_env),
            hares_types::OperatingMode::Heating,
            "once the cutout clears, the restored hysteresis keeps the element on"
        );
        let mut p = ports();
        eq_cutout
            .step(&normal_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(resolved_setpoint_c(&eq_cutout), 54.0);
        assert!(
            eq_cutout
                .telemetry()
                .get(tk::ELECTRIC_POWER_W)
                .unwrap_or(0.0)
                > 0.0,
            "the committed step must keep heating after a transient cutout preview"
        );

        // Case 2: grid outage during a preview pass.
        let mut eq_outage = build_firing_ramped_wh();
        let mut outage_env = env(21.0);
        outage_env.grid.voltage_pu = 0.0;
        assert_eq!(
            eq_outage.update_control(&outage_env),
            hares_types::OperatingMode::Off,
            "a de-energized bus forces Off during preview"
        );
        assert_eq!(resolved_setpoint_c(&eq_outage), 52.0);
        assert!(
            eq_outage.upper_element_on,
            "an outage preview must restore the prior element hysteresis flag"
        );

        assert_eq!(
            eq_outage.update_control(&normal_env),
            hares_types::OperatingMode::Heating,
            "once power is present, the restored hysteresis keeps the element on"
        );
        let mut p = ports();
        eq_outage
            .step(&normal_env, Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(resolved_setpoint_c(&eq_outage), 54.0);
        assert!(
            eq_outage
                .telemetry()
                .get(tk::ELECTRIC_POWER_W)
                .unwrap_or(0.0)
                > 0.0,
            "the committed step must keep heating after a transient outage preview"
        );
    }

    #[test]
    fn element_kw_present_and_equals_electric_kw_when_heating() {
        let mut eq = ResistanceWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let electric_w = eq
            .telemetry()
            .get(tk::ELECTRIC_KW)
            .expect("ELECTRIC_KW must be present");
        let element_w = eq
            .telemetry()
            .get(tk::ELEMENT_KW)
            .expect("ELEMENT_KW must be present");

        assert!(
            electric_w > 0.0,
            "WH must be heating for this test to be meaningful"
        );
        assert!(
            (element_w - electric_w).abs() < 1e-9,
            "element_w {element_w:.6} must equal electric_w {electric_w:.6}"
        );
    }

    #[test]
    fn twelve_node_tank_element_positions_match_ochre() {
        let mut typed = typed_config();
        typed.tank_nodes = Some(12);
        let cfg = config_from_typed(typed);
        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        assert_eq!(
            eq.upper_node, 2,
            "12-node tank: upper element must be at node 2"
        );
        assert_eq!(
            eq.lower_node, 9,
            "12-node tank: lower element must be at node 9"
        );
    }

    #[test]
    fn default_node_tank_element_positions() {
        let cfg = config_from_typed(typed_config());
        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        assert_eq!(
            eq.upper_node, 0,
            "default 6-node tank: upper element must be at node 0"
        );
        assert_eq!(
            eq.lower_node,
            eq.tank.node_temps().len() - 1,
            "default 6-node tank: lower element must be at last node"
        );
    }

    #[test]
    fn outlet_temp_c_telemetry_present_with_draw() {
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(55.0);
        typed.setpoint_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.1);
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let outlet = eq
            .telemetry()
            .get(tk::OUTLET_TEMP_C)
            .expect("OUTLET_TEMP_C must be present");
        assert!(
            outlet > 0.0,
            "OUTLET_TEMP_C should be > 0 when there is a draw, got {outlet}"
        );
    }

    #[test]
    fn outlet_temp_c_telemetry_present_without_draw() {
        let mut typed = typed_config();
        typed.initial_tank_temp_c = Some(55.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = config_from_typed(typed);

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let outlet = eq
            .telemetry()
            .get(tk::OUTLET_TEMP_C)
            .expect("OUTLET_TEMP_C must be present");
        let tank_avg = eq
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("TANK_AVG_TEMP_C must be present");
        assert!(
            (outlet - tank_avg).abs() < 1.0,
            "OUTLET_TEMP_C should equal tank avg temp with no draw: outlet={outlet}, tank_avg={tank_avg}"
        );
    }
}

#[cfg(test)]
mod element_priority_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, GridState, OperatingMode, PortSlots, ThermalAccumulator,
        WeatherState, ZoneId, ZoneState,
    };

    use super::{ElementPriorityMode, ResistanceWH};
    use crate::{Equipment, EquipmentConfig};

    fn env_state() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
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
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// Build a config with both elements cold (initial_tank_temp_c well below setpoint).
    /// max_tank_temp_c is set high so the safety clamp never interferes.
    fn cold_config(mode: &str) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            crate::ElectricResistanceWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: Some(300.0),
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                element_power_w: None,
                max_setpoint_ramp_rate_c_per_min: None,
                element_priority_mode: Some(mode.to_string()),
                jacket_r_value_m2_k_w: None,
                max_combined_power_w: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                branch_circuit: None,
            },
        )
        .unwrap()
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

    #[test]
    fn init_errors_on_unknown_element_priority_mode() {
        // A typo must not silently become MasterSlave: the mode decides
        // whether both elements can draw power at once.
        let cfg = cold_config("Simultaneus");
        let mut eq = ResistanceWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env_state())
            .expect_err("unknown element_priority_mode must fail init");
        assert!(
            format!("{err:?}").contains("element_priority_mode"),
            "error must name the offending key, got {err:?}"
        );
    }

    #[test]
    fn accepted_element_priority_mode_spellings_parse() {
        for (mode, expected) in [
            ("Simultaneous", ElementPriorityMode::Simultaneous),
            ("simultaneous", ElementPriorityMode::Simultaneous),
            ("MasterSlave", ElementPriorityMode::MasterSlave),
            ("master slave", ElementPriorityMode::MasterSlave),
        ] {
            let cfg = cold_config(mode);
            let mut eq = ResistanceWH::new(cfg.clone());
            eq.init(&cfg, &env_state()).unwrap();
            assert_eq!(eq.element_priority, expected, "spelling '{mode}'");
        }
    }

    /// MasterSlave: when the upper element has a call for heat, the lower element
    /// must be locked out even if its own thermostat also calls for heat.
    #[test]
    fn master_slave_upper_firing_locks_out_lower() {
        let cfg = cold_config("MasterSlave");
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();
        // Tank is at 40°C; setpoint=52, deadband=2. Both upper and lower thermostats call.
        // Upper element has priority → lower must be locked out.
        let mode = wh.update_control(&env_state());
        assert!(
            wh.upper_element_on,
            "upper element must fire in MasterSlave mode"
        );
        assert!(
            !wh.lower_element_on,
            "lower element must be locked out when upper is firing"
        );
        assert_eq!(mode, OperatingMode::Heating);
    }

    /// MasterSlave: once the upper node is heated above setpoint, the upper element
    /// turns off and the lower element is free to respond to its own call for heat.
    #[test]
    fn master_slave_upper_satisfied_allows_lower() {
        let cfg = cold_config("MasterSlave");
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();
        // Heat the upper node above setpoint using the same energy as the existing
        // passing test `lower_element_runs_after_upper_is_satisfied`, which concentrates
        // heat enough to satisfy the upper thermostat without heating the whole tank.
        wh.tank
            .heat_node(wh.upper_node, 200_000.0, Duration::from_secs(120))
            .unwrap();
        // Lower node stays cold (40°C), so lower thermostat still calls.
        let mode = wh.update_control(&env_state());
        assert!(
            !wh.upper_element_on,
            "upper element must be off when upper node is above setpoint"
        );
        assert!(
            wh.lower_element_on,
            "lower element must fire once upper is satisfied"
        );
        assert_eq!(mode, OperatingMode::Heating);
    }

    /// Simultaneous: both elements fire independently when both thermostats call.
    #[test]
    fn simultaneous_both_elements_can_fire_together() {
        let cfg = cold_config("Simultaneous");
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();
        // Tank is uniformly cold at 40°C; both thermostats call for heat.
        let mode = wh.update_control(&env_state());
        assert!(
            wh.upper_element_on,
            "upper element must fire in Simultaneous mode"
        );
        assert!(
            wh.lower_element_on,
            "lower element must also fire in Simultaneous mode"
        );
        assert_eq!(mode, OperatingMode::Heating);
    }

    /// MasterSlave recovery: upper fires first until satisfied, then lower takes over.
    /// Verify the transition is clean with no overlap.
    #[test]
    fn master_slave_recovery_sequence_no_overlap() {
        let cfg = cold_config("MasterSlave");
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();

        // Initially both nodes cold -- upper fires, lower locked out.
        wh.update_control(&env_state());
        assert!(wh.upper_element_on);
        assert!(!wh.lower_element_on);

        // Heat upper node above setpoint (same energy as the passing baseline test).
        wh.tank
            .heat_node(wh.upper_node, 200_000.0, Duration::from_secs(120))
            .unwrap();

        // Upper satisfied; lower takes over.
        wh.update_control(&env_state());
        assert!(!wh.upper_element_on, "upper must turn off when satisfied");
        assert!(
            wh.lower_element_on,
            "lower must take over after upper is satisfied"
        );

        // Verify they never both fire at the same time in MasterSlave.
        assert!(
            !(wh.upper_element_on && wh.lower_element_on),
            "MasterSlave must never fire both elements simultaneously"
        );
    }

    /// ModeOverride::Off disables both elements regardless of priority mode.
    #[test]
    fn mode_override_off_disables_both_in_either_mode() {
        for mode_str in ["MasterSlave", "Simultaneous"] {
            let cfg = cold_config(mode_str);
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &env_state()).unwrap();
            wh.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .unwrap();
            let mode = wh.update_control(&env_state());
            assert!(
                !wh.upper_element_on,
                "upper must be off with ModeOverride::Off ({mode_str})"
            );
            assert!(
                !wh.lower_element_on,
                "lower must be off with ModeOverride::Off ({mode_str})"
            );
            assert_eq!(mode, OperatingMode::Off, "mode must be Off ({mode_str})");
        }
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the resistance WH back to its own thermostat.
    #[test]
    fn mode_release_returns_the_elements_to_their_own_thermostat() {
        for mode_str in ["MasterSlave", "Simultaneous"] {
            let cfg = cold_config(mode_str);
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &env_state()).unwrap();
            wh.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .unwrap();
            assert_eq!(wh.update_control(&env_state()), OperatingMode::Off);

            wh.apply_control(&ControlSignal::ModeOverrideRelease)
                .unwrap();
            let mode = wh.update_control(&env_state());
            assert_ne!(
                mode,
                OperatingMode::Off,
                "the release must return the WH to its own thermostat ({mode_str})"
            );
            assert!(
                wh.upper_element_on || wh.lower_element_on,
                "a cold tank must fire an element after the release ({mode_str})"
            );
        }
    }

    /// Verify state round-trip preserves the element_priority field.
    #[test]
    fn state_round_trip_preserves_element_priority() {
        for (mode_str, expected_mode) in [
            ("MasterSlave", ElementPriorityMode::MasterSlave),
            ("Simultaneous", ElementPriorityMode::Simultaneous),
        ] {
            let cfg = cold_config(mode_str);
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &env_state()).unwrap();

            let mut p = ports();
            wh.step(&env_state(), Duration::from_secs(60), &mut p)
                .unwrap();
            let saved = wh.save_state().unwrap();

            let mut restored = ResistanceWH::new(cfg.clone());
            restored.init(&cfg, &env_state()).unwrap();
            restored.load_state(&saved).unwrap();

            assert_eq!(
                restored.element_priority, expected_mode,
                "element_priority must survive save/load round-trip ({mode_str})"
            );
        }
    }

    #[test]
    fn state_round_trip_preserves_dr_state() {
        use hares_types::{ControlSignal, DRLevel};

        let cfg = cold_config("MasterSlave");
        let environment = env_state();

        let mut eq = ResistanceWH::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: Some(300.0),
        })
        .unwrap();

        let saved = eq.save_state().unwrap();

        let mut restored = ResistanceWH::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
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

    /// Simultaneous mode with ideal capacity: upper node slightly below deadband
    /// floor (low duty) and lower node far below (high duty) must produce
    /// independent duties for each element.
    #[test]
    fn simultaneous_ideal_capacity_independent_duties() {
        let mut env = env_state();
        // 5-minute timestep to activate ideal capacity mode.
        env.time_res = ChronoDuration::seconds(300);

        let cfg = cold_config("Simultaneous");
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env).unwrap();

        // setpoint=52, deadband=2 => deadband floor = 50°C.
        // Upper node at 49.5°C: just below the floor, so upper element fires (small deficit).
        // Lower node at 30°C: far below floor (large deficit).
        // Upper node at 49.5°C < (52 - 2) = 50°C floor, so thermostat calls for heat on first step.
        wh.tank.node_temps_mut()[wh.upper_node] = 49.5;
        wh.tank.node_temps_mut()[wh.lower_node] = 30.0;

        let mut p = ports();
        wh.step(&env, Duration::from_secs(300), &mut p).unwrap();

        let upper_w = wh
            .telemetry()
            .get(hares_types::telemetry_keys::UPPER_ELEMENT_POWER_W)
            .unwrap_or(0.0);
        let lower_w = wh
            .telemetry()
            .get(hares_types::telemetry_keys::LOWER_ELEMENT_POWER_W)
            .unwrap_or(0.0);

        assert!(
            upper_w > 0.0,
            "upper element should deliver some power (node is 2.5K below setpoint)"
        );
        assert!(
            lower_w > 0.0,
            "lower element should deliver power (node is 22K below setpoint)"
        );
        assert!(
            lower_w > upper_w,
            "lower element (cold node) must have higher duty than upper (near setpoint): \
             upper={upper_w:.1} W, lower={lower_w:.1} W"
        );
    }

    // --- Coarse-step ideal capacity targets the effective setpoint ---

    /// Coarse-step (dt >= 5 min) ideal-capacity sizing must target the
    /// control setpoint of the step, not the raw configured one. Under a
    /// High DR event (a -6 C setback with a 0.8 load fraction) an element
    /// that fires must drive its node toward 46 C and never past it, for
    /// the master upper and slave lower elements alike, and one 900 s
    /// step must land where fifteen 60 s steps land.
    #[test]
    fn coarse_step_ideal_capacity_targets_the_dr_setback_setpoint() {
        let mut env = env_state();
        env.time_res = ChronoDuration::seconds(900);
        let cfg = cold_config("MasterSlave");
        let dr = || ControlSignal::DemandResponse {
            level: hares_types::DRLevel::High,
            duration_s: None,
        };

        let step_900 = |temps: &[f64]| -> Vec<f64> {
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &env).unwrap();
            wh.apply_control(&dr()).unwrap();
            wh.tank.node_temps_mut().copy_from_slice(temps);
            let mut p = ports();
            wh.step(&env, Duration::from_secs(900), &mut p).unwrap();
            wh.tank.node_temps().to_vec()
        };
        let steps_60 = |temps: &[f64]| -> Vec<f64> {
            let mut fine = env_state();
            fine.time_res = ChronoDuration::seconds(60);
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &fine).unwrap();
            wh.apply_control(&dr()).unwrap();
            wh.tank.node_temps_mut().copy_from_slice(temps);
            let mut p = ports();
            for _ in 0..15 {
                wh.step(&fine, Duration::from_secs(60), &mut p).unwrap();
            }
            wh.tank.node_temps().to_vec()
        };

        // Six nodes by default: node 0 is the master upper element, node 5
        // the slave lower.
        let element_layout = ResistanceWH::new(cfg.clone());
        let (upper, lower) = (element_layout.upper_node, element_layout.lower_node);
        assert_eq!(upper, 0);
        assert_eq!(lower, 5);

        // Upper (master) fires: the whole tank at 43 C sits below the
        // setback's deadband floor (46 - 2 = 44), so the upper element
        // heats and the slave lower stays locked out.
        let start_upper = [43.0; 6];
        let coarse_upper = step_900(&start_upper);
        assert!(
            coarse_upper[upper] > 43.0,
            "the upper element must keep heating toward the setback setpoint, got {}",
            coarse_upper[upper]
        );
        assert!(
            coarse_upper[upper] <= 46.0,
            "ideal-capacity sizing must not heat past the 46 C setback setpoint, got {}",
            coarse_upper[upper]
        );
        let fine_upper = steps_60(&start_upper);
        assert!(
            (coarse_upper[upper] - fine_upper[upper]).abs() <= 1.5,
            "one 900 s step must match fifteen 60 s steps at the setback \
             setpoint: coarse {}, fine {}",
            coarse_upper[upper],
            fine_upper[upper]
        );

        // Lower (slave) fires: a warm upper stack leaves the lower sensor
        // (nodes 4 and 5 averaged) as the only one below the floor.
        let start_lower = [47.0, 47.0, 47.0, 47.0, 43.0, 43.0];
        let coarse_lower = step_900(&start_lower);
        assert!(
            coarse_lower[lower] > 43.0,
            "the lower element must keep heating toward the setback setpoint, got {}",
            coarse_lower[lower]
        );
        assert!(
            coarse_lower[lower] <= 46.0,
            "ideal-capacity sizing must not heat past the 46 C setback setpoint, got {}",
            coarse_lower[lower]
        );
        let fine_lower = steps_60(&start_lower);
        assert!(
            (coarse_lower[lower] - fine_lower[lower]).abs() <= 2.5,
            "one 900 s step must match fifteen 60 s steps at the setback \
             setpoint: coarse {}, fine {}",
            coarse_lower[lower],
            fine_lower[lower]
        );
    }

    /// Coarse-step sizing reads the setpoint after `step` commits the ramp,
    /// so a ramp-limited change bounds this step rather than heating to the
    /// old or eventual target setpoint.
    #[test]
    fn coarse_step_ideal_capacity_uses_the_ramp_limited_setpoint() {
        let base = cold_config("MasterSlave");
        let mut typed = base
            .typed::<crate::ElectricResistanceWaterHeaterConfig>()
            .expect("the cold config is typed");
        typed.initial_tank_temp_c = Some(46.0);
        typed.max_setpoint_ramp_rate_c_per_min = Some(0.2);
        let cfg = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut env = env_state();
        env.time_res = ChronoDuration::seconds(900);
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env).unwrap();
        wh.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(40.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();

        let mut p = ports();
        wh.step(&env, Duration::from_secs(900), &mut p).unwrap();

        // Fifteen minutes at 0.2 C/min lower the 52 C setpoint to 49 C.
        // The cold upper node calls below the 47 C deadband floor and ideal
        // sizing lands at 49 C, not the old 52 C or eventual 40 C target.
        // Inter-node conduction leaves a small deficit below the target.
        let upper = wh.tank.node_temps()[wh.upper_node];
        assert!(
            (upper - 49.0).abs() < 0.01,
            "the upper node must follow this step's ramp-limited 49 C setpoint, got {upper}"
        );
    }

    /// Coarse-step ideal-capacity sizing must also honor the
    /// `UnavailablePeriods` freeze-protection setpoint: with the
    /// `water_heater` row zeroed but the bus still energized, an element
    /// caught mid-heat must top out at 2 C, not the raw 52 C, and land
    /// where fifteen 60 s steps land, while a warm tank never fires
    /// through the window.
    #[test]
    fn coarse_step_ideal_capacity_targets_the_freeze_protection_setpoint() {
        let mut outage = env_state();
        outage.time_res = ChronoDuration::seconds(900);
        outage.unavailable_periods.power_outage = true;
        let cfg = cold_config("MasterSlave");

        let step_900 = |temps: &[f64]| -> Vec<f64> {
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &outage).unwrap();
            // The element is on when the window opens: the hysteresis
            // holds it against the 2 C freeze setpoint, not the 0 C
            // deadband floor a cold start would use.
            wh.upper_element_on = true;
            wh.tank.node_temps_mut().copy_from_slice(temps);
            let mut p = ports();
            wh.step(&outage, Duration::from_secs(900), &mut p).unwrap();
            wh.tank.node_temps().to_vec()
        };
        let steps_60 = |temps: &[f64]| -> Vec<f64> {
            let mut fine = env_state();
            fine.time_res = ChronoDuration::seconds(60);
            fine.unavailable_periods.power_outage = true;
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(&cfg, &fine).unwrap();
            wh.upper_element_on = true;
            wh.tank.node_temps_mut().copy_from_slice(temps);
            let mut p = ports();
            for _ in 0..15 {
                wh.step(&fine, Duration::from_secs(60), &mut p).unwrap();
            }
            wh.tank.node_temps().to_vec()
        };
        let element_layout = ResistanceWH::new(cfg.clone());
        let upper = element_layout.upper_node;

        // Caught mid-heat just below the freeze setpoint: the element
        // tops the node out at 2 C, where sizing to the raw 52 C
        // setpoint would drive it past 30 C in one step.
        let start = [1.0; 6];
        let coarse = step_900(&start);
        assert!(
            coarse[upper] > 1.0,
            "the element caught mid-heat must keep warming toward the freeze \
             setpoint, got {}",
            coarse[upper]
        );
        assert!(
            coarse[upper] <= 2.0 + 1e-9,
            "ideal-capacity sizing must not heat past the 2 C freeze setpoint, got {}",
            coarse[upper]
        );
        let fine = steps_60(&start);
        assert!(
            (coarse[upper] - fine[upper]).abs() <= 2.5,
            "one 900 s step must match fifteen 60 s steps at the freeze \
             setpoint: coarse {}, fine {}",
            coarse[upper],
            fine[upper]
        );

        // A warm tank never fires through the window: only standby cooling.
        let warm = step_900(&[40.0; 6]);
        assert!(
            warm[upper] < 40.0,
            "a tank above the freeze setpoint must not heat through the window, got {}",
            warm[upper]
        );
    }

    /// Tempered-draw mixing keeps deciding against the raw configured
    /// setpoint even while a freeze-protection window holds the control
    /// setpoint at 2 C: an appliance hot draw tempers identically with
    /// and without the window, and the mixing valve's withdrawal
    /// reduction actually shows in the tank.
    #[test]
    fn tempered_draw_mixing_keeps_the_raw_setpoint_during_freeze_protection() {
        let base = cold_config("MasterSlave");
        let mut typed = crate::ElectricResistanceWaterHeaterConfig {
            initial_tank_temp_c: Some(52.0),
            hot_draw_temp_c: Some(45.0),
            // A flat 24 h profile: the constant-source config variant is
            // not a valid serialized payload, so the profile carries the
            // fixed appliance draw.
            appliance_draw_flow_rate_source: Some(
                hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday: [0.05; 24],
                    weekend: [0.05; 24],
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                },
            ),
            ..base
                .typed::<crate::ElectricResistanceWaterHeaterConfig>()
                .expect("the cold config is typed")
        };
        let tempered_cfg = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed.clone(),
        )
        .unwrap();
        // A hot delivery target at the tank temperature defeats the TMV's
        // withdrawal reduction: the counterfactual the tempered run needs
        // to beat.
        typed.hot_draw_temp_c = Some(52.0);
        let untempered_cfg = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap();

        let draw_step = |cfg: &EquipmentConfig, outage: bool| -> f64 {
            let mut env = env_state();
            env.time_res = ChronoDuration::seconds(900);
            env.unavailable_periods.power_outage = outage;
            let mut wh = ResistanceWH::new(cfg.clone());
            wh.init(cfg, &env).unwrap();
            let mut p = ports();
            wh.step(&env, Duration::from_secs(900), &mut p).unwrap();
            wh.tank.stored_energy_j()
        };

        // The 52 C tank sits above the 45 C hot delivery target, so the
        // mixing valve (raw setpoint 52 > 40.6 tempered target) tempers
        // the draw: the tank must retain identical energy whether the
        // freeze-protection window is in force or not, because the TMV
        // guard reads the raw setpoint either way.
        let without_window_j = draw_step(&tempered_cfg, false);
        let with_window_j = draw_step(&tempered_cfg, true);
        assert!(
            (without_window_j - with_window_j).abs() < 1.0,
            "the freeze-protection window must not change tempered mixing: \
             stored energy {} J without the window vs {} J with it",
            without_window_j,
            with_window_j
        );

        // And the reduction is real: the same draw untempered (a hot
        // delivery target at the tank temperature) drains strictly more
        // heat from the tank.
        let untempered_j = draw_step(&untempered_cfg, false);
        assert!(
            untempered_j < without_window_j,
            "tempered mixing must reduce the tank withdrawal: tempered stored energy {} J \
             must sit above the untempered {} J",
            without_window_j,
            untempered_j
        );
    }

    /// Simultaneous mode with `max_combined_power_w` set: when both elements fire,
    /// the upper element gets its full power (priority) and the lower element is
    /// clamped to keep total power ≤ max_combined_power_w.
    /// Default elements: 4,500 W each → 9,000 W combined.
    /// max_combined_power_w = 7,200 W → lower limited to 7,200 - 4,500 = 2,700 W.
    #[test]
    fn simultaneous_max_combined_power_clamps_lower_element() {
        let cfg = crate::ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(52.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(40.0),
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: Some("Simultaneous".to_string()),
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: Some(7_200.0),
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        };
        let config = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            cfg,
        )
        .unwrap();

        let mut wh = ResistanceWH::new(config.clone());
        wh.init(&config, &env_state()).unwrap();

        let mut p = ports();
        wh.step(&env_state(), Duration::from_secs(60), &mut p)
            .unwrap();

        let upper_w = wh
            .telemetry()
            .get(hares_types::telemetry_keys::UPPER_ELEMENT_POWER_W)
            .unwrap_or(0.0);
        let lower_w = wh
            .telemetry()
            .get(hares_types::telemetry_keys::LOWER_ELEMENT_POWER_W)
            .unwrap_or(0.0);
        let total_w = upper_w + lower_w;

        assert!(upper_w > 0.0, "upper element must fire");
        assert!(
            lower_w > 0.0,
            "lower element fires but must be clamped, not zero"
        );
        assert!(
            total_w <= 7_200.0 + 1.0,
            "total power {total_w:.1} W must not exceed max_combined_power_w=7200 W"
        );
        assert!(
            lower_w < 4_500.0,
            "lower element power {lower_w:.1} W must be below rated 4500 W, \
             clamped to make room for upper element"
        );
    }

    /// A ceiling below one element's rating still bounds the combined draw:
    /// upper-element priority allocates the ceiling to the upper element
    /// rather than leaving that element unclamped.
    #[test]
    fn simultaneous_max_combined_power_below_upper_rating_clamps_both_elements() {
        let base = cold_config("Simultaneous");
        let typed = crate::ElectricResistanceWaterHeaterConfig {
            max_combined_power_w: Some(1_000.0),
            ..base
                .typed::<crate::ElectricResistanceWaterHeaterConfig>()
                .expect("the cold config is typed")
        };
        let config = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut wh = ResistanceWH::new(config.clone());
        wh.init(&config, &env_state()).unwrap();

        let mut p = ports();
        wh.step(&env_state(), Duration::from_secs(60), &mut p)
            .unwrap();

        let upper_w = wh
            .telemetry()
            .get(hares_types::telemetry_keys::UPPER_ELEMENT_POWER_W)
            .unwrap_or(0.0);
        let lower_w = wh
            .telemetry()
            .get(hares_types::telemetry_keys::LOWER_ELEMENT_POWER_W)
            .unwrap_or(0.0);
        assert_eq!(upper_w, 1_000.0, "upper-element priority uses the ceiling");
        assert_eq!(lower_w, 0.0, "no ceiling remains for the lower element");
        assert!(
            upper_w + lower_w <= 1_000.0,
            "the configured ceiling must bound the actual combined draw"
        );
    }

    /// Regression: MasterSlave mode is unaffected by max_combined_power_w.
    /// The clamping only engages for Simultaneous mode. MasterSlave already
    /// enforces single-element operation by hardware interlock.
    #[test]
    fn master_slave_unaffected_by_max_combined_power() {
        for max_w in [None, Some(7_200.0)] {
            let cfg = crate::ElectricResistanceWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: Some(300.0),
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                element_power_w: None,
                max_setpoint_ramp_rate_c_per_min: None,
                element_priority_mode: Some("MasterSlave".to_string()),
                jacket_r_value_m2_k_w: None,
                max_combined_power_w: max_w,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                branch_circuit: None,
            };
            let config = EquipmentConfig::from_typed(
                "WH".to_string(),
                "Resistance Water Heater".to_string(),
                cfg,
            )
            .unwrap();

            let mut wh = ResistanceWH::new(config.clone());
            wh.init(&config, &env_state()).unwrap();

            let mut p = ports();
            wh.step(&env_state(), Duration::from_secs(60), &mut p)
                .unwrap();

            let upper_w = wh
                .telemetry()
                .get(hares_types::telemetry_keys::UPPER_ELEMENT_POWER_W)
                .unwrap_or(0.0);
            let lower_w = wh
                .telemetry()
                .get(hares_types::telemetry_keys::LOWER_ELEMENT_POWER_W)
                .unwrap_or(0.0);

            assert!(
                upper_w > 0.0,
                "MasterSlave upper element must fire (max_w={max_w:?})"
            );
            assert_eq!(
                lower_w, 0.0,
                "MasterSlave lower element must be locked out (max_w={max_w:?})"
            );
        }
    }

    /// Save/load round-trip preserves `max_combined_power_w`.
    #[test]
    fn state_round_trip_preserves_max_combined_power_w() {
        let cfg = crate::ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(52.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(40.0),
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: Some("Simultaneous".to_string()),
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: Some(6_500.0),
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        };
        let config = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            cfg,
        )
        .unwrap();

        let mut wh = ResistanceWH::new(config.clone());
        wh.init(&config, &env_state()).unwrap();
        assert_eq!(wh.max_combined_power_w, Some(6_500.0));

        let saved = wh.save_state().unwrap();

        let mut restored = ResistanceWH::new(config.clone());
        restored.init(&config, &env_state()).unwrap();
        restored.load_state(&saved).unwrap();

        assert_eq!(
            restored.max_combined_power_w,
            Some(6_500.0),
            "max_combined_power_w must survive save/load round-trip"
        );
    }

    /// The checkpoint-restore contract on the default-reset restorers:
    /// `load_state` ends with `self.core_output = CoreOutput::default()` —
    /// every field `None` — while the descriptor declares `ELECTRIC |
    /// REACTIVE | HAS_MODE`. `validate_core_contract`'s presence rules
    /// (`equipment.rs`: a declared capability with a `None` field is a
    /// hard error — `missing state.operating_mode`, `missing
    /// flows.electric_w`, `missing flows.reactive_power_var`) therefore
    /// reject the restored output. A checkpoint must restore a state the
    /// workspace's own contract validation accepts (the contract the EV
    /// var-support and Battery mid-charge restore fixes established);
    /// sibling restores that rebuild a populated, guard-consistent output
    /// (Battery) meet it, and the next step always can — the restore
    /// should publish a populated idle output rather than a default one.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = cold_config("MasterSlave");
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env_state()).unwrap();
        let mut p = ports();
        wh.step(&env_state(), Duration::from_secs(60), &mut p)
            .unwrap();

        let checkpoint = wh.save_state().expect("save water heater checkpoint");
        let mut restored = ResistanceWH::new(cold_config("MasterSlave"));
        let cfg2 = cold_config("MasterSlave");
        restored.init(&cfg2, &env_state()).unwrap();
        restored
            .load_state(&checkpoint)
            .expect("restore checkpoint");

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect(
            "a restored checkpoint must satisfy the core contract (presence rules \
                 and mode/flow guard)",
        );
    }
}

#[cfg(test)]
mod ambient_tests {
    use chrono::TimeZone;
    use hares_types::{EnvironmentState, ZoneId};

    use super::ResistanceWH;
    use crate::{ElectricResistanceWaterHeaterConfig, Equipment, EquipmentConfig};
    use hares_types::AmbientLocation;

    /// `ElectricResistanceWaterHeaterConfig` with the shared test defaults
    /// and the given zone wiring.
    fn typed_config() -> ElectricResistanceWaterHeaterConfig {
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(52.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(40.0),
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        }
    }

    /// Environment with a known conditioned-zone temperature and outdoor
    /// temperature, and the precomputed ambient series for that pair per the
    /// table: heated max(12.0, 20.0) = 20.0, buffer max(12.0, 10.0) = 12.0,
    /// non-freezing max(2.0, 4.44) = 4.44.
    fn ambient_test_env(conditioned_temp_c: f64, outdoor_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: super::super::siting::test_ambient_air(),
            zones: vec![hares_types::ZoneState {
                id: ZoneId(1),
                temperature_c: conditioned_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: hares_types::WeatherState {
                outdoor_temp_c,
                mains_temp_c: 10.0,
                ..Default::default()
            },
            grid: hares_types::GridState {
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
            current_time: chrono::FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// An electric resistance water heater in an HPXML location with no modeled
    /// zone runs against the "other housing unit" ambient series instead of a
    /// zone id: the conditioned zone's temperature read directly.
    #[test]
    fn resistance_ambient_source_for_other_housing_unit_location() {
        let typed = ElectricResistanceWaterHeaterConfig {
            zone_id: None,
            zone_type: Some("other housing unit".to_string()),
            ..typed_config()
        };
        let cfg = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = ResistanceWH::new(cfg.clone());
        let e = ambient_test_env(22.0, 2.0);
        eq.init(&cfg, &e).unwrap();
        assert_eq!(
            eq.ambient_location(),
            Some(AmbientLocation::OtherHousingUnit),
            "init must resolve the classified ambient placement"
        );
        assert_eq!(eq.descriptor().zone, None);
        assert!((eq.siting.dry_bulb_c(&e, "WH").unwrap() - 22.0).abs() < 1e-9);
    }

    #[test]
    fn resistance_errors_on_unresolved_zone_and_unclassified_location() {
        let typed = ElectricResistanceWaterHeaterConfig {
            zone_id: None,
            zone_type: Some("in between somewhere".to_string()),
            ..typed_config()
        };
        let cfg = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = ResistanceWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &ambient_test_env(21.0, 10.0))
            .expect_err("an unclassifiable location with no zone must fail init");
        let message = err.to_string();
        assert!(
            message.contains("WH"),
            "the error must name the water heater, got: {message}"
        );
        assert!(
            message.contains("in between somewhere"),
            "the error must name the unresolved zone_type, got: {message}"
        );
    }

    fn resistance_config(zone_id: Option<u16>, zone_type: Option<&str>) -> EquipmentConfig {
        let typed = ElectricResistanceWaterHeaterConfig {
            zone_id,
            zone_type: zone_type.map(str::to_string),
            ..typed_config()
        };
        EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap()
    }

    /// A water heater whose config names neither a zone nor an HPXML
    /// location has no placement: init must fail naming the equipment
    /// instead of running in whichever zone happens to be first.
    #[test]
    fn resistance_errors_when_neither_zone_nor_location_resolves() {
        let cfg = resistance_config(None, None);
        let mut eq = ResistanceWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &ambient_test_env(21.0, 10.0))
            .expect_err("no zone_id and no location must fail init");
        assert!(
            err.to_string().contains("WH"),
            "the error must name the water heater, got: {err}"
        );
    }

    /// "Other housing unit" reads the conditioned zone's air; when that air
    /// is not available for the step the heater must fail the step rather
    /// than substitute the outdoor temperature.
    #[test]
    fn resistance_other_housing_unit_errors_when_conditioned_air_is_unavailable() {
        let cfg = resistance_config(None, Some("other housing unit"));
        let mut eq = ResistanceWH::new(cfg.clone());
        let mut e = ambient_test_env(22.0, 2.0);
        eq.init(&cfg, &e).unwrap();
        e.ambient_other_space_c.other_housing_unit = None;
        let mut ports = hares_types::PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        eq.step(&e, std::time::Duration::from_secs(60), &mut ports)
            .expect_err("missing conditioned-zone air must fail the step");
    }

    /// A tank in a location with no modeled zone loses its standing heat to
    /// that location's ambient, never into a modeled zone.
    #[test]
    fn ambient_placed_resistance_heater_contributes_nothing_to_any_zone() {
        let cfg = resistance_config(None, Some("other heated space"));
        let mut eq = ResistanceWH::new(cfg.clone());
        let e = ambient_test_env(22.0, 2.0);
        eq.init(&cfg, &e).unwrap();
        let mut ports = hares_types::PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        for _ in 0..10 {
            eq.step(&e, std::time::Duration::from_secs(60), &mut ports)
                .unwrap();
        }
        let zone = &ports.thermal[0];
        assert_eq!(
            (
                zone.sensible_gain_w,
                zone.radiant_gain_w,
                zone.latent_gain_w
            ),
            (0.0, 0.0, 0.0),
            "an ambient-placed tank must not add heat to zone 1"
        );
        assert!(
            eq.ports()
                .iter()
                .all(|p| p.port_type != hares_types::PortType::Thermal),
            "an ambient-placed tank declares no thermal port"
        );
    }
}

#[cfg(test)]
mod branch_circuit_tests {
    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ElectricalService, EnvironmentState, GridState, Warning, WeatherState, ZoneId, ZoneState,
    };

    use super::{BranchCircuitConfig, ResistanceWH};
    use crate::{ElectricResistanceWaterHeaterConfig, Equipment, EquipmentConfig};

    fn env() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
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
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn config(
        element_power_w: f64,
        priority: &str,
        max_combined_power_w: Option<f64>,
        branch_circuit: Option<BranchCircuitConfig>,
    ) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            ElectricResistanceWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: Some(300.0),
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                element_power_w: Some(element_power_w),
                max_setpoint_ramp_rate_c_per_min: None,
                element_priority_mode: Some(priority.to_string()),
                jacket_r_value_m2_k_w: None,
                max_combined_power_w,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                branch_circuit,
            },
        )
        .expect("the config serializes")
    }

    /// Init the heater with `service` and drain its init warnings. When
    /// `per_element_w` is given, the per-element powers are set directly after
    /// the config-driven init and the adequacy predicate re-runs: the config
    /// carries one power for both elements, so this is the only way to reach
    /// an asymmetric pair.
    fn init_warnings(
        cfg: &EquipmentConfig,
        service: ElectricalService,
        per_element_w: Option<(f64, f64)>,
    ) -> crate::Result<Vec<Warning>> {
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.set_electrical_service(service);
        wh.init(cfg, &env())?;
        if let Some((upper, lower)) = per_element_w {
            wh.upper_element_power_w = upper;
            wh.lower_element_power_w = lower;
            wh.warnings.clear();
            let current = wh
                .electrical_service
                .unwrap_or_else(ElectricalService::north_america_split_phase);
            wh.warnings.extend(
                wh.assess_branch_circuit(current, true)?
                    .into_iter()
                    .map(crate::ElectricalServiceWarning::into_warning),
            );
        }
        let mut out = Vec::new();
        wh.drain_warnings(&mut out);
        Ok(out)
    }

    #[test]
    fn nec_default_branch_warns_above_5760_w() {
        let cases: &[(f64, f64, Option<f64>, bool)] = &[
            // Symmetric overload: 2 x 4,500 W.
            (4_500.0, 4_500.0, None, true),
            // Asymmetric overload: 5,500 + 3,500 W, same 9,000 W sum.
            (5_500.0, 3_500.0, None, true),
            // An unsafe clamp still leaves the effective draw above the limit.
            (4_500.0, 4_500.0, Some(7_000.0), true),
            // A safe clamp suppresses the warning.
            (4_500.0, 4_500.0, Some(5_000.0), false),
            // Exactly at the 5,760 W limit is not an overload.
            (2_880.0, 2_880.0, None, false),
        ];
        for (upper_w, lower_w, max_combined_power_w, expect_warning) in cases {
            // The config carries one power for both elements, so only the
            // asymmetric pair needs the per-element test seam.
            let cfg = config(*upper_w, "Simultaneous", *max_combined_power_w, None);
            let per_element = (upper_w != lower_w).then_some((*upper_w, *lower_w));
            let warnings = init_warnings(
                &cfg,
                ElectricalService::north_america_split_phase(),
                per_element,
            )
            .expect("init succeeds");
            assert_eq!(
                !warnings.is_empty(),
                *expect_warning,
                "elements {upper_w} + {lower_w} W with clamp {max_combined_power_w:?}: \
                 expected warning = {expect_warning}, got {warnings:?}"
            );
            if *expect_warning {
                assert_eq!(
                    warnings.len(),
                    1,
                    "exactly one overload warning, got {warnings:?}"
                );
                assert!(
                    warnings[0].message.contains("5760") || warnings[0].message.contains("5,760"),
                    "the warning states the limit, got: {}",
                    warnings[0].message
                );
            }
        }
    }

    #[test]
    fn explicit_iec_branches_compute_their_limit_and_warn_only_above_it() {
        let single_phase = BranchCircuitConfig {
            voltage_v: None,
            breaker_a: 20,
            phase_count: Some(1),
            continuous_derate: Some(1.0),
        };
        // 230 V * 20 A * 1.0 = 4,600 W.
        let at_limit = config(2_300.0, "Simultaneous", None, Some(single_phase));
        let warnings = init_warnings(&at_limit, ElectricalService::iec_single_phase_230v(), None)
            .expect("init succeeds");
        assert!(
            warnings.is_empty(),
            "a 4,600 W draw on a 4,600 W branch must not warn, got {warnings:?}"
        );

        let above = config(2_301.0, "Simultaneous", None, Some(single_phase));
        let warnings = init_warnings(&above, ElectricalService::iec_single_phase_230v(), None)
            .expect("init succeeds");
        assert_eq!(warnings.len(), 1, "above the 4,600 W limit warns once");

        let three_phase = BranchCircuitConfig {
            voltage_v: None,
            breaker_a: 16,
            phase_count: None,
            continuous_derate: None,
        };
        // 400 V * 16 A * sqrt(3) = 11,085.125 W. A 10,000 W draw
        // distinguishes the defaults from a one-phase branch or an 80%
        // derate, both of which would incorrectly warn here.
        let within = config(5_000.0, "Simultaneous", None, Some(three_phase));
        let warnings = init_warnings(&within, ElectricalService::iec_three_phase_400v(), None)
            .expect("init succeeds");
        assert!(
            warnings.is_empty(),
            "10,000 W is below the default three-phase IEC limit, got {warnings:?}"
        );

        let above = config(5_543.0, "Simultaneous", None, Some(three_phase));
        let warnings = init_warnings(&above, ElectricalService::iec_three_phase_400v(), None)
            .expect("init succeeds");
        assert_eq!(
            warnings.len(),
            1,
            "2 x 5,543 W = 11,086 W exceeds the 11,085.1 W three-phase limit"
        );
        assert!(
            warnings[0].message.contains("11085") || warnings[0].message.contains("11,085"),
            "the warning states the three-phase limit, got: {}",
            warnings[0].message
        );
    }

    #[test]
    fn absent_branch_circuit_on_iec_warns_adequacy_is_unverified() {
        // Even a very-low-draw heater has no declared breaker against which
        // to verify adequacy; this must not depend on crossing an invented limit.
        let cfg = config(100.0, "Simultaneous", None, None);
        let warnings = init_warnings(&cfg, ElectricalService::iec_single_phase_230v(), None)
            .expect("init succeeds");
        assert_eq!(
            warnings.len(),
            1,
            "an IEC service without a branch circuit raises one unverified warning"
        );
        assert!(
            warnings[0].message.contains("unverified"),
            "the warning states the adequacy is unverified, got: {}",
            warnings[0].message
        );
    }

    #[test]
    fn master_slave_skips_the_adequacy_check() {
        let cfg = config(4_500.0, "MasterSlave", None, None);
        for service in [
            ElectricalService::north_america_split_phase(),
            ElectricalService::iec_single_phase_230v(),
        ] {
            let warnings = init_warnings(&cfg, service, None).expect("init succeeds");
            assert!(
                warnings.is_empty(),
                "master-slave operation needs no simultaneous-element check, got {warnings:?}"
            );
        }
    }

    #[test]
    fn incompatible_branch_phase_count_fails_closed() {
        let three_phase = BranchCircuitConfig {
            voltage_v: None,
            breaker_a: 30,
            phase_count: Some(3),
            continuous_derate: Some(0.80),
        };
        for service in [
            ElectricalService::north_america_split_phase(),
            ElectricalService::iec_single_phase_230v(),
        ] {
            let cfg = config(4_500.0, "MasterSlave", None, Some(three_phase));
            let err = init_warnings(&cfg, service, None)
                .expect_err("a three-phase branch on a single-phase service must fail");
            assert!(
                err.to_string().contains("phase_count"),
                "the error names the incompatible phase count, got: {err}"
            );
        }
    }

    #[test]
    fn out_of_tolerance_branch_voltage_fails_closed() {
        let cases = [
            (
                ElectricalService::north_america_split_phase(),
                BranchCircuitConfig {
                    voltage_v: Some(600.0),
                    breaker_a: 30,
                    phase_count: Some(1),
                    continuous_derate: Some(0.80),
                },
            ),
            (
                ElectricalService::iec_three_phase_400v(),
                BranchCircuitConfig {
                    voltage_v: Some(100.0),
                    breaker_a: 16,
                    phase_count: Some(1),
                    continuous_derate: Some(1.0),
                },
            ),
        ];
        for (service, branch_circuit) in cases {
            let cfg = config(4_500.0, "MasterSlave", None, Some(branch_circuit));
            let err = init_warnings(&cfg, service, None)
                .expect_err("a branch voltage far from the service phase voltage must fail");
            assert!(
                err.to_string().contains("voltage_v"),
                "the error names the out-of-tolerance voltage, got: {err}"
            );
        }
    }

    #[test]
    fn branch_circuit_voltage_accepts_exact_service_tolerance_boundaries() {
        for (service, phase_voltage_v) in [
            (ElectricalService::iec_single_phase_230v(), 230.0),
            (ElectricalService::iec_three_phase_400v(), 400.0),
        ] {
            for voltage_v in [phase_voltage_v * 0.95, phase_voltage_v * 1.05] {
                let branch_circuit = BranchCircuitConfig {
                    voltage_v: Some(voltage_v),
                    breaker_a: 20,
                    phase_count: None,
                    continuous_derate: None,
                };
                let cfg = config(4_500.0, "MasterSlave", None, Some(branch_circuit));
                init_warnings(&cfg, service, None).unwrap_or_else(|err| {
                    panic!(
                        "{voltage_v} V is exactly on the 5% boundary around \
                         {phase_voltage_v} V: {err}"
                    )
                });
            }
        }
    }

    #[test]
    fn a_single_phase_branch_on_three_phase_wye_defaults_to_line_to_neutral() {
        // 230 V L-N * 20 A * 1.0 = 4,600 W. A 5,000 W draw exceeds
        // that limit but would fit if 400 V L-L were used incorrectly.
        let branch_circuit = BranchCircuitConfig {
            voltage_v: None,
            breaker_a: 20,
            phase_count: Some(1),
            continuous_derate: Some(1.0),
        };
        let cfg = config(2_500.0, "Simultaneous", None, Some(branch_circuit));
        let warnings = init_warnings(&cfg, ElectricalService::iec_three_phase_400v(), None)
            .expect("a 1-phase branch on a three-phase wye service is accepted");
        assert_eq!(
            warnings.len(),
            1,
            "2 x 2,500 W = 5,000 W exceeds the 4,600 W line-to-neutral limit"
        );
        assert!(
            warnings[0].message.contains("4600"),
            "the warning uses the line-to-neutral limit, got: {}",
            warnings[0].message
        );
    }

    #[test]
    fn a_single_phase_208v_line_to_line_branch_on_208y_wye_is_accepted_and_checked() {
        let service = ElectricalService::north_america_three_phase_208v();

        // Explicit 208 V L-L single-phase branch on 208Y/120 V NEC service:
        // 208 V * 30 A * 0.80 = 4,992 W continuous limit.
        let branch_208v = BranchCircuitConfig {
            voltage_v: Some(208.0),
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: None,
        };
        let within = config(2_496.0, "Simultaneous", None, Some(branch_208v));
        let warnings = init_warnings(&within, service, None)
            .expect("a 208 V L-L single-phase branch on 208Y/120 wye must be accepted");
        assert!(
            warnings.is_empty(),
            "2 x 2,496 W = 4,992 W fits the 208 V / 30 A / 80% branch, got {warnings:?}"
        );

        let above = config(2_500.0, "Simultaneous", None, Some(branch_208v));
        let warnings = init_warnings(&above, service, None).expect("init succeeds");
        assert_eq!(
            warnings.len(),
            1,
            "2 x 2,500 W = 5,000 W exceeds the 4,992 W 208 V branch limit"
        );
        assert!(
            warnings[0].message.contains("4992"),
            "the warning reports the 208 V L-L limit (4992 W), got: {}",
            warnings[0].message
        );

        // Exact 5% tolerance boundaries around 208 V L-L and 120 V L-N are accepted.
        for voltage_v in [120.0 * 0.95, 120.0 * 1.05, 208.0 * 0.95, 208.0 * 1.05] {
            let branch = BranchCircuitConfig {
                voltage_v: Some(voltage_v),
                breaker_a: 30,
                phase_count: Some(1),
                continuous_derate: None,
            };
            let cfg = config(2_000.0, "MasterSlave", None, Some(branch));
            init_warnings(&cfg, service, None)
                .unwrap_or_else(|err| panic!("{voltage_v} V must be accepted on 208Y/120: {err}"));
        }

        // Omitting voltage_v still defaults to 120 V L-N (120 * 30 * 0.80 = 2,880 W).
        let branch_default_ln = BranchCircuitConfig {
            voltage_v: None,
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: None,
        };
        let cfg_ln = config(1_500.0, "Simultaneous", None, Some(branch_default_ln));
        let warnings = init_warnings(&cfg_ln, service, None).expect("init succeeds");
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].message.contains("2880"),
            "omitted voltage_v must keep the 120 V L-N default (2880 W), got: {}",
            warnings[0].message
        );

        // 240 V is outside 5% of both 120 V L-N and 208 V L-L and fails closed
        // naming both valid single-phase voltages.
        let branch_invalid = BranchCircuitConfig {
            voltage_v: Some(240.0),
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: None,
        };
        let cfg_invalid = config(2_000.0, "MasterSlave", None, Some(branch_invalid));
        let err = init_warnings(&cfg_invalid, service, None)
            .expect_err("240 V must fail closed on a 208Y/120 V wye service");
        let msg = err.to_string();
        assert!(
            msg.contains("voltage_v") && msg.contains("120") && msg.contains("208"),
            "error must name voltage_v and both valid single-phase service voltages (120 V, 208 V), got: {msg}"
        );
    }

    fn initialized_heater(cfg: &EquipmentConfig, service: ElectricalService) -> ResistanceWH {
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.set_electrical_service(service);
        wh.init(cfg, &env()).expect("the heater initializes");
        wh
    }

    #[test]
    fn validate_rejects_incompatible_live_service_for_any_priority() {
        let split_phase = ElectricalService::north_america_split_phase();
        let branch_240v = BranchCircuitConfig {
            voltage_v: Some(240.0),
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: Some(0.80),
        };
        for priority in ["MasterSlave", "Simultaneous"] {
            let cfg = config(4_500.0, priority, None, Some(branch_240v));
            let wh = initialized_heater(&cfg, split_phase);
            let incompatible_voltage = ElectricalService::north_america_three_phase_208v();
            let err = wh
                .validate_electrical_service(incompatible_voltage)
                .expect_err("a 240 V single-phase branch fails on a 208Y/120 V service");
            assert!(
                err.to_string().contains("voltage_v"),
                "{priority}: the error names voltage_v: {err}"
            );
        }

        let branch_three_phase = BranchCircuitConfig {
            voltage_v: None,
            breaker_a: 16,
            phase_count: Some(3),
            continuous_derate: None,
        };
        let cfg = config(4_500.0, "MasterSlave", None, Some(branch_three_phase));
        let wh = initialized_heater(&cfg, ElectricalService::iec_three_phase_400v());
        let err = wh
            .validate_electrical_service(ElectricalService::iec_single_phase_230v())
            .expect_err("a three-phase branch fails on a single-phase service");
        assert!(
            err.to_string().contains("phase_count"),
            "the error names phase_count: {err}"
        );
    }

    #[test]
    fn validate_accepts_exact_voltage_tolerance_boundaries() {
        let branch_at_boundary = BranchCircuitConfig {
            voltage_v: Some(250.0 * 0.95),
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: None,
        };
        let cfg = config(4_500.0, "MasterSlave", None, Some(branch_at_boundary));
        let wh = initialized_heater(&cfg, ElectricalService::north_america_split_phase());
        let candidate = ElectricalService {
            line_to_neutral_v: 125.0,
            line_to_line_v: Some(250.0),
            ..ElectricalService::north_america_split_phase()
        };
        wh.validate_electrical_service(candidate)
            .expect("exactly 5% below the 250 V phase voltage is accepted");

        let mut branch_below = branch_at_boundary;
        branch_below.voltage_v = Some(250.0 * 0.95 - 0.1);
        let cfg = config(4_500.0, "MasterSlave", None, Some(branch_below));
        let wh = initialized_heater(&cfg, ElectricalService::north_america_split_phase());
        let err = wh
            .validate_electrical_service(candidate)
            .expect_err("0.1 V below the 5% boundary must fail closed");
        assert!(err.to_string().contains("voltage_v"), "{err}");
    }

    #[test]
    fn validate_returns_adequacy_warnings_only_on_branch_relevant_changes() {
        let split_phase = ElectricalService::north_america_split_phase();
        let branch = BranchCircuitConfig {
            voltage_v: None,
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: Some(0.80),
        };
        let cfg = config(4_500.0, "Simultaneous", None, Some(branch));
        let wh = initialized_heater(&cfg, split_phase);

        let ampacity_only = ElectricalService {
            main_breaker_a: Some(150),
            busbar_rating_a: Some(200),
            ..split_phase
        };
        assert!(
            wh.validate_electrical_service(ampacity_only)
                .expect("ampacity-only change is compatible")
                .is_empty(),
            "ampacity-only changes must emit zero duplicate adequacy warnings"
        );

        let branch_changed = ElectricalService::north_america_three_phase_208v();
        let warnings = wh
            .validate_electrical_service(branch_changed)
            .expect("a 208Y/120 V service accepts the single-phase branch");
        assert_eq!(
            warnings.len(),
            1,
            "a branch-relevant service change reports its adequacy warning"
        );
        assert!(
            warnings[0].warning().message.contains("2880"),
            "warning states the 120 V / 30 A / 80% limit: {}",
            warnings[0].warning().message
        );
    }

    #[test]
    fn validate_suppresses_iec_unverified_warning_on_ampacity_only_change() {
        let iec = ElectricalService::iec_single_phase_230v();
        let cfg = config(4_500.0, "Simultaneous", None, None);
        let wh = initialized_heater(&cfg, iec);

        let ampacity_only = ElectricalService {
            main_breaker_a: Some(40),
            ..iec
        };
        assert!(
            wh.validate_electrical_service(ampacity_only)
                .expect("ampacity-only change is compatible")
                .is_empty(),
            "an ampacity-only change on an absent IEC branch must not re-warn"
        );
        let warnings = wh
            .validate_electrical_service(ElectricalService::north_america_split_phase())
            .expect("changing the standard to NEC resolves a default branch");
        assert_eq!(warnings.len(), 1, "the default NEC branch overloads");
        assert!(
            warnings[0].warning().message.contains("5760")
                || warnings[0].warning().message.contains("5,760"),
            "warning states the NEC default limit: {}",
            warnings[0].warning().message
        );
    }

    #[test]
    fn validation_uses_restored_element_priority() {
        let split_phase = ElectricalService::north_america_split_phase();
        let branch = BranchCircuitConfig {
            voltage_v: Some(240.0),
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: Some(0.80),
        };
        let donor = initialized_heater(
            &config(4_500.0, "Simultaneous", None, Some(branch)),
            split_phase,
        );
        let state = donor.save_state().expect("save simultaneous state");
        let mut restored = initialized_heater(
            &config(4_500.0, "MasterSlave", None, Some(branch)),
            split_phase,
        );
        restored.load_state(&state).expect("restore donor state");

        let warnings = restored
            .validate_electrical_service(ElectricalService::iec_single_phase_230v())
            .expect("the 240 V branch is compatible with a 230 V service");

        assert_eq!(
            warnings.len(),
            1,
            "restored simultaneous operation warns on both elements' combined draw"
        );
    }

    #[test]
    fn validation_uses_restored_combined_power_ceiling() {
        let split_phase = ElectricalService::north_america_split_phase();
        let branch = BranchCircuitConfig {
            voltage_v: Some(240.0),
            breaker_a: 30,
            phase_count: Some(1),
            continuous_derate: Some(0.80),
        };
        let donor = initialized_heater(
            &config(4_500.0, "Simultaneous", Some(5_000.0), Some(branch)),
            split_phase,
        );
        let state = donor.save_state().expect("save clamped state");
        let mut restored = initialized_heater(
            &config(4_500.0, "Simultaneous", None, Some(branch)),
            split_phase,
        );
        restored.load_state(&state).expect("restore donor state");

        let warnings = restored
            .validate_electrical_service(ElectricalService::iec_single_phase_230v())
            .expect("the 240 V branch is compatible with a 230 V service");

        assert!(
            warnings.is_empty(),
            "the restored 5000 W ceiling is adequate; the destination's unclamped 9000 W draw is not used"
        );
    }

    #[test]
    fn init_emits_distinct_structured_tracing_events_with_numeric_fields() {
        use crate::tracing_capture::{CapturedFieldValue, WarningCapture};

        let overload_capture =
            WarningCapture::new("simultaneous-element draw exceeds the branch-circuit limit");
        let _overload_guard = overload_capture.install();
        let overload_cfg = config(4_500.0, "Simultaneous", None, None);
        let mut wh = ResistanceWH::new(overload_cfg.clone());
        wh.set_equipment_id(hares_types::EquipmentId(42))
            .expect("assign equipment id");
        wh.set_electrical_service(ElectricalService::north_america_split_phase());
        wh.init(&overload_cfg, &env()).expect("init succeeds");
        let overload_events = overload_capture.events();
        assert_eq!(overload_events.len(), 1, "one overload tracing event");
        let overload = &overload_events[0];
        assert_eq!(
            overload.message,
            "simultaneous-element draw exceeds the branch-circuit limit"
        );
        assert_eq!(
            overload.fields.get("equipment_id"),
            Some(&CapturedFieldValue::U64(42))
        );
        assert_eq!(
            overload.fields.get("equipment_name"),
            Some(&CapturedFieldValue::Text("WH".to_string()))
        );
        assert_eq!(
            overload.fields.get("combined_w"),
            Some(&CapturedFieldValue::F64(9_000.0))
        );
        assert_eq!(
            overload.fields.get("branch_limit_w"),
            Some(&CapturedFieldValue::F64(5_760.0))
        );
        assert_eq!(
            overload.fields.get("branch_voltage_v"),
            Some(&CapturedFieldValue::F64(240.0))
        );
        assert_eq!(
            overload.fields.get("branch_breaker_a"),
            Some(&CapturedFieldValue::U64(30))
        );
        drop(_overload_guard);

        let iec_capture = WarningCapture::new(
            "simultaneous-element branch-circuit adequacy is unverified: \
             no branch_circuit is configured on an IEC service",
        );
        let _iec_guard = iec_capture.install();
        let iec_cfg = config(3_000.0, "Simultaneous", None, None);
        let mut iec_wh = ResistanceWH::new(iec_cfg.clone());
        iec_wh
            .set_equipment_id(hares_types::EquipmentId(77))
            .expect("assign equipment id");
        iec_wh.set_electrical_service(ElectricalService::iec_single_phase_230v());
        iec_wh.init(&iec_cfg, &env()).expect("init succeeds");
        let iec_events = iec_capture.events();
        assert_eq!(iec_events.len(), 1, "one IEC-unverified tracing event");
        let iec = &iec_events[0];
        assert_eq!(
            iec.message,
            "simultaneous-element branch-circuit adequacy is unverified: \
             no branch_circuit is configured on an IEC service"
        );
        assert_eq!(
            iec.fields.get("equipment_id"),
            Some(&CapturedFieldValue::U64(77))
        );
        assert_eq!(
            iec.fields.get("equipment_name"),
            Some(&CapturedFieldValue::Text("WH".to_string()))
        );
        assert_eq!(
            iec.fields.get("combined_w"),
            Some(&CapturedFieldValue::F64(6_000.0))
        );
    }
}
