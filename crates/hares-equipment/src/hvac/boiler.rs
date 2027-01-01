//! Electric and gas boiler models.

use std::borrow::Cow;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentHealthCounts, EquipmentId, ExecutionStage, FluidDomainPayload,
    FluidNodeId, FluidType, FuelPower, FuelType, HaresError, HeatTransferDirection,
    HvacControllerSnapshot, HvacControllerUpdate, LoopId, OperatingMode, PortContribution,
    PortDeclaration, PortSlots, ResolvedHvacController, Telemetry, TelemetryField,
    TelemetrySlotCache, ThermalCategory, Warning,
};
use serde::{Deserialize, Serialize};

use hares_types::telemetry_keys as tk;

use crate::hvac::heating_config::{ElectricBoilerConfig, GasBoilerConfig};
use crate::{
    Equipment, EquipmentConfig, EquipmentRegistry, ThermostatSetpointState, load_versioned,
    try_save_versioned,
};

use super::{
    HvacEquipment, HvacEquipmentType, RuntimeSetpointOverride, ThermostatMode,
    core_config::require_typed_with_source_context,
    helpers::{
        HvacHelperTelemetryCaches, SimpleHeatingPreviewInputs, advance_simple_heating_dr_duration,
        apply_simple_heating_ideal_capacity_control, apply_simple_hvac_controller_update,
        apply_simple_mode_override_and_dr, apply_simple_mode_override_in_control,
        combustion_fuel_from_config, lookup_zone, loop_id_from_config, outage_forces_off,
        prepare_heating_control, prepare_simple_hvac_controller_update,
        preview_simple_heating_call, register_ebm_telemetry_keys, require_loop_id,
        resolve_setpoints_for_control_shortcut, served_zone_ports, simple_heating_forced_off,
        simple_heating_ideal_capacity_has_delivery, simple_heating_ideal_forced_off,
        simple_heating_setpoint_state, simple_hvac_controller_snapshot, step_equivalent_battery,
        unavailable_period_forces_off, update_heating_control,
        validate_checkpointed_simple_heating_controller, write_ebm_telemetry,
    },
};
use crate::config::{constructor_equipment_id, constructor_zone_id};

use hares_physics::constants::cp_j_kg_k;

/// Default condensing boiler outlet temperature [C] (150 F).
/// ASHRAE HVAC Systems and Equipment Ch.32 "Boilers": condensing boilers
/// are designed for ~65.6 °C (150 °F) outlet temperature to maximize
/// flue-gas condensation and latent-heat recovery.
const DEFAULT_CONDENSING_OUTLET_TEMP_C: f64 = 65.56;

/// Default non-condensing boiler outlet temperature [C] (180 F).
/// ASHRAE HVAC Systems and Equipment Ch.32 "Boilers": traditional
/// non-condensing cast-iron boilers typically operate at 82.2 °C (180 °F)
/// supply temperature to prevent flue-gas condensation and corrosion of
/// the heat exchanger.
const DEFAULT_NON_CONDENSING_OUTLET_TEMP_C: f64 = 82.22;

/// Default hydronic return water temperature [°C] (158 °F).
/// ASHRAE HVAC Systems and Equipment Ch.32 "Boilers": non-condensing boilers
/// must maintain return water temperature >= 70 °C to avoid sustained
/// flue-gas condensation and corrosion.
const DEFAULT_RETURN_TEMP_C: f64 = 70.0;

/// Default gas boiler AFUE. DOE 10 CFR Part 430, federal minimum.
const DEFAULT_GAS_BOILER_AFUE: f64 = 0.8;
/// The flue's share of the combustion residual (the balance is the jacket
/// share that heats the boiler's space). ASHRAE: a non-condensing boiler's
/// jacket loses a few percent of the fuel input while the flue carries the
/// balance of the ~20 percent residual.
const DEFAULT_GAS_BOILER_FLUE_LOSS_FRACTION: f64 = 0.9;

const DEFAULT_CONDENSING_EIR_COEFFS: [f64; 6] = [
    1.058_343_061,
    -0.052_650_153,
    -0.008_727_2,
    -0.001_742_217,
    0.000_003_337_15,
    0.000_513_723,
];
const DEFAULT_NON_CONDENSING_EIR_COEFFS: [f64; 10] = [
    1.111_720_116,
    0.078_614_078,
    -0.400_425_756,
    0.0,
    -0.000_156_783,
    0.009_384_599,
    0.234_257_955,
    0.000_001_329_27,
    -0.004_446_701,
    -0.000_012_249_8,
];

pub struct ElectricBoiler {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    hvac: HvacEquipment,
    rated_capacity_w: f64,
    eir: f64,
    loop_id: Option<LoopId>,
    fluid_type: FluidType,
    flow_rate_kg_s: f64,
    default_return_temp_c: f64,
    /// Hydronic circulation-pump electric draw [kW], from `fan_power_w`
    /// (same config surface as the gas boiler; 0.0 when unspecified).
    pump_w: f64,
    operating_mode: OperatingMode,
    run_time_s: f64,
    /// Cached by the current control pair from
    /// `HvacEquipment::use_ideal_capacity`; simple heating always routes
    /// through ideal-capacity control so `ideal_target()` participates in the
    /// solver feedback loop at every timestep.
    use_ideal: bool,
    /// External ModeOverride control (sticky).
    mode_override: Option<OperatingMode>,
    /// External DemandResponse level (sticky).
    dr_level: DRLevel,
    /// Seconds left on a finite demand-response event; `None` while unbounded.
    dr_duration_remaining_s: Option<f64>,
    /// Whether the fluid domain has published a payload this run. The
    /// absent-payload escape is bounded: silent before the first publish,
    /// a counted degradation after it.
    fluid_payload_seen: bool,
    /// Absent-payload steps since the last health drain (after the first
    /// publish; the count reaches the run's health through
    /// `take_health_counts`).
    fluid_payload_absences: u64,
    /// Whether this run already warned on a late absent payload: the
    /// first one carries the detail, the rest are counted silently in
    /// the run's health (the once-per-run warning pattern), so a payload
    /// starved for the rest of a year does not flood the run's warning
    /// log and tracing with a line per step.
    fluid_absence_warned: bool,
    /// Warnings raised since the last drain (the late absent-payload
    /// degradations; they reach the run's warning log through
    /// `drain_warnings`).
    warnings: Vec<Warning>,
    /// The class ZIP row for the primary component (resistive
    /// element, class default pf 1.0 → Q exactly zero): its real polynomial
    /// scales the element's draw and delivered heat at the bus voltage
    /// through the recorded deep-sag form.
    zip: hares_physics::zip::ResolvedZip,
    /// The hydronic circulation-pump motor component's REACTIVE row (pf
    /// 0.84), derived at init via `hvac::reactive::secondary_motor_zip`:
    /// the reactive sum's surface, the unit-level pf = 0.0 sentinel
    /// included. The pump's REAL response never consults this row; it
    /// evaluates the physical `hvac::reactive::LOOP_PUMP_ZIP` row.
    pump_zip: hares_physics::zip::ZipLoad,
    /// Memos of `zip.pf` and `pump_zip.pf`'s tangents, refreshed when the
    /// owning rows are (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    pump_zip_pf_cache: hares_physics::zip::PowerFactorCache,
    /// The moment's nominal component draw of the most recent step (W, the
    /// element's and pump's pre-scaling sum at the reference voltage):
    /// the premise aggregate's weight for this unit, which un-scales the
    /// stepped draw through the assembled response it reports. `None` when
    /// the step drew nothing.
    last_nominal_draw_w: Option<f64>,
    telemetry_caches: BoilerTelemetryCaches,
}

pub struct GasBoiler {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    hvac: HvacEquipment,
    rated_capacity_w: f64,
    loop_id: Option<LoopId>,
    fluid_type: FluidType,
    flow_rate_kg_s: f64,
    default_return_temp_c: f64,
    outlet_temp_c: f64,
    fuel_type: FuelType,
    eir_max: f64,
    pump_w: f64,
    condensing: bool,
    /// Share of the combustion residual leaving through the flue (outdoors);
    /// the complement is the jacket share that heats the surrounding space.
    flue_loss_fraction: f64,
    condensing_eir_coeffs: [f64; 6],
    non_condensing_eir_coeffs: [f64; 10],
    operating_mode: OperatingMode,
    run_time_s: f64,
    /// Cached by the current control pair from
    /// `HvacEquipment::use_ideal_capacity`; simple heating always routes
    /// through ideal-capacity control so `ideal_target()` participates in the
    /// solver feedback loop at every timestep.
    use_ideal: bool,
    /// External ModeOverride control (sticky).
    mode_override: Option<OperatingMode>,
    /// External DemandResponse level (sticky).
    dr_level: DRLevel,
    /// Seconds left on a finite demand-response event; `None` while unbounded.
    dr_duration_remaining_s: Option<f64>,
    /// Whether the fluid domain has published a payload this run: the
    /// absent-payload escape is silent only before the first publish.
    fluid_payload_seen: bool,
    /// Absent-payload steps since the last health drain (after the first
    /// publish).
    fluid_payload_absences: u64,
    /// Whether this run already warned on a late absent payload: the
    /// first one carries the detail, the rest are counted silently in
    /// the run's health (the once-per-run warning pattern).
    fluid_absence_warned: bool,
    /// Warnings raised since the last drain (the late absent-payload
    /// degradations).
    warnings: Vec<Warning>,
    /// The class ZIP row: circulation pump motor pf 0.84; the pump's draw
    /// evaluates the row's real polynomial at the bus voltage through the
    /// recorded deep-sag form; Q comes from ZipLoad::reactive_var.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    telemetry_caches: BoilerTelemetryCaches,
}

/// Version 3: the fluid domain's first-publish marker is persisted (the
/// absent-payload escape's bound survives a checkpoint resume).
/// Version 4: the electric boiler's assembled base is persisted with the
/// moment draw it un-scales (the gas boiler stores `None`).
/// Version 5: the declared load fraction no longer scales the served surfaces
/// (the sequential allocator sets the served share), so a v4 blob's magnitudes
/// are not the values this build writes and are refused.
/// Version 6: the controller snapshot and finite demand-response duration
/// persist alongside the runtime event band.
const BOILER_CHECKPOINT_VERSION: u32 = 6;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BoilerState {
    mode: ThermostatMode,
    duty_cycle: f64,
    last_mode_switch_at: Option<DateTime<FixedOffset>>,
    runtime_setpoints: Option<RuntimeSetpointOverride>,
    /// The hysteresis in force, which a named `ThermalSetpoint` may have set.
    thermostat_hysteresis_c: f64,
    controller: HvacControllerSnapshot,
    operating_mode: OperatingMode,
    run_time_s: f64,
    electric_w: f64,
    /// The moment's assembled base (the element's and pump's pre-scaling
    /// draw), the pair to `electric_w`: the premise aggregate un-scales the
    /// checkpointed draw through it.
    last_nominal_draw_w: Option<f64>,
    fuel_input_w: f64,
    thermal_output_w: f64,
    eir: f64,
    supply_temp_c: f64,
    return_temp_c: f64,
    mode_override: Option<OperatingMode>,
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
    /// The fluid domain has published a payload this run (bounds the
    /// absent-payload escape across a checkpoint resume).
    fluid_payload_seen: bool,
}

/// Slot caches for the boiler hot-loop telemetry writes and the shared HVAC
/// helper channels, so a steady-state step resolves each dense slot without
/// hashing its key. A schema change (re-init or restore) refreshes a cache in
/// place. Electric and gas boilers share the struct: each instance owns its
/// own caches.
#[derive(Debug, Default)]
struct BoilerTelemetryCaches {
    electric_kw: TelemetrySlotCache,
    pump_power_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    thermal_output_w: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
    jacket_loss_w: TelemetrySlotCache,
    eir: TelemetrySlotCache,
    runtime_fraction: TelemetrySlotCache,
    part_load_ratio: TelemetrySlotCache,
    boiler_cp_used_j_kg_k: TelemetrySlotCache,
    supply_temp_c: TelemetrySlotCache,
    return_temp_c: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
    heating_setpoint_c: TelemetrySlotCache,
    helpers: HvacHelperTelemetryCaches,
}

impl ElectricBoiler {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        let loop_id = loop_id_from_config(&config, &["loop_id", "hydronic_loop_id"]);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed("Electric Boiler"),
            zone,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Thermal,
            control_capabilities: ControlCapabilities::THERMAL_SETPOINT
                | ControlCapabilities::THERMAL_SETPOINT_DELTA
                | ControlCapabilities::IDEAL_CAPACITY
                | ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::DEMAND_RESPONSE
                | ControlCapabilities::NON_HVAC_ZONE_INPUT,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_MODE
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_SETPOINT,
            telemetry_fields: electric_boiler_telemetry_fields(),
            zone_type: None,
        };

        Self {
            descriptor,
            ports: vec![PortDeclaration::electrical(), declared_fluid_port(loop_id)],
            telemetry: electric_boiler_default_telemetry(),
            core_output: CoreOutput::default(),
            hvac: HvacEquipment::new(HvacEquipmentType::Boiler, zone),
            rated_capacity_w: 0.0,
            eir: 1.0,
            loop_id,
            fluid_type: FluidType::Water,
            flow_rate_kg_s: 0.0,
            default_return_temp_c: DEFAULT_RETURN_TEMP_C,
            pump_w: 0.0,
            operating_mode: OperatingMode::Off,
            run_time_s: 0.0,
            use_ideal: false,
            mode_override: None,
            dr_level: DRLevel::Normal,
            dr_duration_remaining_s: None,
            fluid_payload_seen: false,
            fluid_payload_absences: 0,
            fluid_absence_warned: false,
            warnings: Vec::new(),
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            pump_zip: hares_physics::zip::ZipLoad::constant_power(),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            pump_zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            last_nominal_draw_w: None,
            telemetry_caches: BoilerTelemetryCaches::default(),
        }
    }
}

impl Equipment for ElectricBoiler {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.hvac.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
        Some(self.hvac.uses_load_to_setpoint_control())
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

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.hvac.reset_stochastic_state();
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
        BOILER_CHECKPOINT_VERSION
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        Some(self.hvac.hvac_controller())
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        prepare_simple_hvac_controller_update(&self.hvac, &self.descriptor, update)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        apply_simple_hvac_controller_update(&mut self.hvac, &self.descriptor, update)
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
        let typed =
            require_typed_with_source_context::<ElectricBoilerConfig>(config, "Electric Boiler")?;
        typed.validate()?;
        self.loop_id = Some(require_loop_id(
            typed.loop_id,
            "Electric Boiler",
            &config.name,
        )?);
        self.hvac.init(config, env)?;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        // The circulation pump is a secondary motor component (pf 0.84); the
        // unit ZIP describes the primary component (resistive element, pf 1.0).
        // The pump's reactive row takes the `secondary_pf.pump` override (only
        // `pf` changes); its real response keeps evaluating the physical
        // `LOOP_PUMP_ZIP` row.
        self.pump_zip = super::reactive::secondary_motor_zip(
            &self.zip,
            super::reactive::secondary_motor_zip_with_pf(
                super::reactive::LOOP_PUMP_ZIP,
                typed.secondary_pf.and_then(|pf| pf.pump),
            ),
        );
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.pump_zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.pump_zip.pf);
        self.rated_capacity_w = typed.capacity_w.max(0.0);
        self.eir = typed.eir;
        self.pump_w = typed.fan_power_w.unwrap_or(0.0);
        self.fluid_type = typed.fluid_type;
        self.flow_rate_kg_s = typed.flow_rate_kg_s.max(0.0);
        self.default_return_temp_c = typed.return_temp_c;
        self.hvac.config.eir_by_stage = vec![self.eir];
        self.hvac.config.heating_capacities_w = vec![self.rated_capacity_w];
        self.hvac.update_zone_heat_fractions()?;
        self.hvac.rebuild_thermal_ports(&mut self.ports, false);
        self.descriptor.zone = self.hvac.config.zone_id;
        // The fluid port's declared loop id and fluid type follow the
        // configuration: rebuild_thermal_ports pushes the thermal ports to
        // the end of the vector, so the fluid port is located by type, not
        // by index. A glycol boiler declares a glycol loop, and a shared
        // loop with a water port is the conflicting-type construction error.
        for port in &mut self.ports {
            if port.port_type == hares_types::PortType::Fluid {
                port.loop_id = self.loop_id;
                port.fluid_type = Some(self.fluid_type);
            }
        }
        self.operating_mode = OperatingMode::Off;
        self.run_time_s = 0.0;
        self.fluid_payload_seen = false;
        self.fluid_payload_absences = 0;
        self.fluid_absence_warned = false;
        self.warnings.clear();
        self.telemetry = electric_boiler_default_telemetry();
        register_ebm_telemetry_keys(&mut self.telemetry);
        self.core_output = CoreOutput::default();
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.use_ideal = self.hvac.use_ideal_capacity(env);
        let bus_id = self.electrical_bus_id();
        prepare_heating_control(
            &mut self.hvac,
            env,
            bus_id,
            self.mode_override,
            self.dr_level,
            &self.descriptor.name,
        );
        self.hvac.control_forced_off =
            simple_heating_forced_off(&self.hvac, env, bus_id, self.mode_override, self.dr_level);
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        // A failed preparation pass fails this control pass closed: the error
        // stays parked for `step()` to take, and no schedule or FSM state
        // moves.
        if self.hvac.has_control_error() {
            self.hvac.clear_control_preparation();
            self.hvac.runtime.duty_cycle = 0.0;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }
        self.use_ideal = self.hvac.use_ideal_capacity(env);
        // Grid outage: a de-energized bus removes supply power for the
        // elements/burner controls and the blower/circulator, so the unit
        // cannot run (and cannot deliver heat) regardless of thermostat
        // calls or overrides. Gated before override handling; islanded
        // (battery/generator-backed) homes keep an energized bus and are
        // not affected. See docs/outage-behavior.md.
        let bus_id = self.electrical_bus_id();
        self.hvac.control_forced_off =
            simple_heating_forced_off(&self.hvac, env, bus_id, self.mode_override, self.dr_level);
        if outage_forces_off(&mut self.hvac, env, bus_id)
            || unavailable_period_forces_off(&mut self.hvac, env, true, false)
        {
            self.hvac.clear_control_preparation();
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }
        if let Some(mode) = apply_simple_mode_override_in_control(
            &mut self.hvac,
            &mut self.mode_override,
            self.dr_level,
            "Electric Boiler",
            env,
        ) {
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            self.operating_mode = mode;
            return mode;
        }
        self.operating_mode =
            match update_heating_control(&mut self.hvac, env, &self.descriptor.name) {
                Ok(mode) => mode,
                Err(err) => {
                    self.hvac.record_control_error(err);
                    OperatingMode::Off
                }
            };
        self.operating_mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.hvac.runtime.ideal_capacity_request_w = None;
        self.hvac.control_forced_off = false;
        if let Some(err) = self.hvac.take_control_error() {
            return Err(err);
        }
        let duty = self.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
        let pump_duty = duty;
        // The declared load fraction no longer scales the served surface; the
        // sequential allocator sets the control request and a zero fraction
        // is held in `Standby` by the control pass.
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the resistive element's draw and its delivered
        // heat evaluate the unit row's real polynomial at the ACTUAL bus
        // voltage (the impedance share, P = V²/R, the row's declared
        // shares honored); the circulation pump motor evaluates its own
        // pump-motor row. The control composition (duty) acts on the
        // rated draw; the voltage response multiplies the result.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let element_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        // The pump's real response evaluates the physical pump-motor row
        // (the sentinel or not: pf = 0.0 is reactive-only and must never
        // flatten it); the sentinel-substituted `pump_zip` row is the
        // reactive sum's surface only.
        let pump_multiplier = super::reactive::secondary_motor_real_multiplier(
            &super::reactive::LOOP_PUMP_ZIP,
            bus_voltage_pu,
        );
        // The moment's nominal component draw: the element's and pump's
        // pre-scaling sum, the composition the scaled draws below evaluate
        // through their own rows. The premise aggregate weights this unit
        // by it and answers the assembled response, the scaled sum over it.
        let element_nominal_w = self.rated_capacity_w * duty * self.eir;
        let pump_nominal_w = if self.rated_capacity_w * duty > 0.0 {
            self.pump_w * pump_duty
        } else {
            0.0
        };
        let nominal_component_w = element_nominal_w + pump_nominal_w;
        let last_nominal_draw_w = (nominal_component_w > 0.0).then_some(nominal_component_w);
        let thermal_output_w = self.rated_capacity_w * duty * element_multiplier;
        let element_w = thermal_output_w * self.eir;
        // Circulation pump runs whenever the boiler delivers heat, drawing
        // its duty-scaled share. The pump-motor row's voltage response
        // multiplies that nominal draw.
        let pump_w = if thermal_output_w > 0.0 {
            pump_nominal_w * pump_multiplier
        } else {
            0.0
        };
        let electric_w = element_w + pump_w;
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the element and circulation pump draw and
        // deliver heat for the energized fraction.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(electric_w);
        let thermal_output_w = availability.served(thermal_output_w);
        let element_w = availability.served(element_w);
        let pump_w = availability.served(pump_w);
        let electric_w = availability.served(electric_w);

        let loop_id = bound_loop_id(self.loop_id, "Electric Boiler", &self.descriptor.name)?;
        let payload_was_seen = self.fluid_payload_seen;
        let return_temp_read = loop_return_temp_c(
            env,
            loop_id,
            "Electric Boiler",
            &self.descriptor.name,
            &mut self.fluid_payload_seen,
        )?;
        let return_temp_c = match return_temp_read {
            Some(temp) => temp,
            None => {
                // The fluid domain published no payload: the configured
                // return temperature covers the step. Before the first
                // publish that is the escape's whole contract (the first
                // step runs before the envelope's first resolve); after
                // it, the absence is a degradation: counted in the run's
                // health, and warned once per run with the detail (the
                // once-per-run pattern keeps a payload starved for the
                // rest of a run from flooding the warning log and the
                // tracing with a line per step).
                if payload_was_seen {
                    self.fluid_payload_absences += 1;
                    if !self.fluid_absence_warned {
                        self.fluid_absence_warned = true;
                        let message = format!(
                            "Electric Boiler '{}': the fluid domain published no payload \
                             this step; the return temperature of loop {loop_id:?} reads \
                             from the configured return temperature until the fluid \
                             domain publishes again; further absent-payload steps are \
                             counted silently in the run health's fluid_payload_absences",
                            self.descriptor.name
                        );
                        tracing::warn!(
                            equipment = %self.descriptor.name,
                            loop_id = ?loop_id,
                            "{message}"
                        );
                        self.warnings
                            .push(Warning::new(self.descriptor.name.clone(), message));
                    }
                }
                self.default_return_temp_c
            }
        };
        let cp_used = cp_j_kg_k(self.fluid_type);
        let supply_temp_c = if self.flow_rate_kg_s > 0.0 {
            return_temp_c + thermal_output_w / (self.flow_rate_kg_s * cp_used)
        } else {
            return_temp_c
        };

        // Per-component reactive (see `hvac::reactive`): the resistance
        // element at the unit ZIP (pf 1.0 → Q ≡ 0), the circulation pump
        // motor at pf 0.84.
        let reactive_power_var = self.zip.reactive_var_cached(
            &self.zip_pf_cache,
            element_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        ) + self.pump_zip.reactive_var_cached(
            &self.pump_zip_pf_cache,
            pump_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        let ebm_window = step_equivalent_battery(&self.hvac, env)?;
        if electric_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (electric_w),
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        if thermal_output_w > 0.0 {
            ports.accumulate(&PortContribution::Fluid {
                loop_id,
                flow_rate_kg_s: self.flow_rate_kg_s,
                supply_temp_c,
                return_temp_c,
                fluid_type: self.fluid_type,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;
            self.hvac.write_zone_thermal_contributions(
                ports,
                thermal_output_w,
                0.0,
                ThermalCategory::HvacHeating,
            )?;
            self.run_time_s += dt.as_secs_f64();
        }

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            electric_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pump_power_kw,
            tk::PUMP_POWER_KW,
            pump_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.thermal_output_w,
            tk::THERMAL_OUTPUT_W,
            thermal_output_w,
        );
        // The runtime fraction and the part-load ratio coincide for a
        // resistance element (EnergyPlus HeatingCoils.cc:1873: `ElecUseLoad
        // *= PartLoadRatio`).
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_fraction,
            tk::RUNTIME_FRACTION,
            duty,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.part_load_ratio,
            tk::PART_LOAD_RATIO,
            duty,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.boiler_cp_used_j_kg_k,
            tk::BOILER_CP_USED_J_KG_K,
            cp_used,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.supply_temp_c,
            tk::SUPPLY_TEMP_C,
            supply_temp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.return_temp_c,
            tk::RETURN_TEMP_C,
            return_temp_c,
        );
        let has_nonzero_flow = electric_w > 0.0 || thermal_output_w != 0.0;
        self.operating_mode = self
            .operating_mode
            .resolve_idle(has_nonzero_flow, Some(thermal_output_w));
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.operating_mode.as_code(),
        );
        let sp = self.hvac.effective_setpoints();
        // Heating-only equipment: setpoint_c is always the heating setpoint (per
        // validate_core_contract requirement that HAS_SETPOINT => setpoint_c is Some).
        let active_setpoint_c = sp.heating_c;
        write_ebm_telemetry(
            ebm_window,
            thermal_output_w,
            &mut self.telemetry,
            &mut self.telemetry_caches.helpers,
        )?;
        // The base commits only after the step's fallible work: a failed
        // step leaves the checkpointed state unchanged.
        self.last_nominal_draw_w = last_nominal_draw_w;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_w.max(0.0))),
                reactive_power_var: Some(reactive_power_var),
                fuel_w: None,
                thermal_output_w: Some(thermal_output_w),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.operating_mode),
                soc: None,
                speed_index: None,
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance::default(),
        };
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heating_setpoint_c,
            tk::HEATING_SETPOINT_C,
            active_setpoint_c,
        );
        advance_simple_heating_dr_duration(
            &mut self.hvac,
            &mut self.dr_level,
            &mut self.dr_duration_remaining_s,
            dt,
        );

        Ok(())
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
        Some(simple_heating_setpoint_state(&self.hvac, self.dr_level))
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        EquipmentHealthCounts {
            curve_index_clamps: 0,
            fluid_payload_absences: std::mem::take(&mut self.fluid_payload_absences),
            cross_tier_deadband_events: self.hvac.take_cross_tier_deadband_count(),
            ideal_capacity_unsolved_steps: 0,
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
        self.hvac.take_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::continuity::capture(
            &self.hvac.thermostat_fsm,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating),
        ))
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        super::continuity::apply_and_publish(
            super::continuity::ContinuityOwner::HvacEquipment(&mut self.hvac),
            state,
            &self.descriptor,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating),
            &mut self.core_output,
            &mut self.telemetry,
            |fsm, _| {
                self.operating_mode = OperatingMode::Off;
                self.run_time_s = 0.0;
                self.use_ideal = false;
                self.last_nominal_draw_w = None;
                self.mode_override = None;
                self.dr_level = DRLevel::Normal;
                self.dr_duration_remaining_s = None;
                self.fluid_payload_seen = false;
                fsm.effective_setpoints().heating_c
            },
        )
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &BoilerState {
                mode: self.hvac.thermostat_fsm.mode,
                duty_cycle: self.hvac.runtime.duty_cycle,
                last_mode_switch_at: self.hvac.thermostat_fsm.last_mode_switch_at,
                runtime_setpoints: self.hvac.thermostat_fsm.runtime_setpoints,
                thermostat_hysteresis_c: self.hvac.thermostat_fsm.thermostat.hysteresis_c,
                controller: simple_hvac_controller_snapshot(&self.hvac),
                operating_mode: self.operating_mode,
                run_time_s: self.run_time_s,
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                last_nominal_draw_w: self.last_nominal_draw_w,
                fuel_input_w: 0.0,
                thermal_output_w: self.telemetry.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                eir: self.eir,
                supply_temp_c: self.telemetry.get(tk::SUPPLY_TEMP_C).unwrap_or(0.0),
                return_temp_c: self.telemetry.get(tk::RETURN_TEMP_C).unwrap_or(0.0),
                mode_override: self.mode_override,
                dr_level: self.dr_level,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                fluid_payload_seen: self.fluid_payload_seen,
            },
            Self::checkpoint_version(),
            "ElectricBoiler",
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
        crate::serial::rollback_core_snapshot(
            state,
            "ElectricBoiler",
            self.descriptor().id,
            |snap| {
                let force_ideal_capacity =
                    snap.extra_bool("ElectricBoiler", self.descriptor().id)?;
                self.load_state(&snap.checkpoint)?;
                self.hvac.force_ideal_capacity = force_ideal_capacity;
                self.telemetry.clone_from(&snap.telemetry);
                self.core_output.clone_from(&snap.core_output);
                Ok(())
            },
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: BoilerState = load_versioned(
            state,
            Self::checkpoint_version(),
            "ElectricBoiler",
            self.descriptor().id,
        )?;
        let supports_remote_dr = self
            .descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE);
        validate_checkpointed_simple_heating_controller(
            &decoded.controller,
            decoded.dr_duration_remaining_s,
            supports_remote_dr,
            self.descriptor.equipment_type.as_ref(),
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
        self.hvac.controller = decoded.controller.metadata();
        self.hvac.thermostat_fsm.mode = decoded.mode;
        self.hvac.runtime.duty_cycle = decoded.duty_cycle;
        self.hvac.thermostat_fsm.last_mode_switch_at = decoded.last_mode_switch_at;
        self.hvac.thermostat_fsm.runtime_setpoints = decoded.runtime_setpoints;
        self.operating_mode = decoded.operating_mode;
        self.run_time_s = decoded.run_time_s;
        self.mode_override = decoded.mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        self.fluid_payload_seen = decoded.fluid_payload_seen;
        // Transient control state is not checkpointed: a restored unit must
        // resolve its own current-step schedules without retaining the
        // replaced run's preparation marker or parked error.
        self.hvac.clear_control_preparation();
        // `set_mode` records both timestamps together, so the persisted
        // switch time also restores the min-on/min-off clock's start.
        self.hvac.thermostat_fsm.mode_start_at = decoded.last_mode_switch_at;
        let _ = self.hvac.take_control_error();
        self.hvac.runtime.ideal_capacity_request_w = None;
        self.hvac.control_forced_off = false;
        // The moment's assembled base restores with the draw it un-scales;
        // a non-finite or non-positive report is no base.
        self.last_nominal_draw_w = decoded
            .last_nominal_draw_w
            .filter(|nominal_w| nominal_w.is_finite() && *nominal_w > 0.0);

        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry
            .insert(tk::THERMAL_OUTPUT_W, decoded.thermal_output_w);
        self.telemetry
            .insert(tk::SUPPLY_TEMP_C, decoded.supply_temp_c);
        self.telemetry
            .insert(tk::RETURN_TEMP_C, decoded.return_temp_c);
        self.telemetry
            .insert(tk::OPERATING_MODE, decoded.operating_mode.as_code());
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal: the flows from the
        // checkpointed `electric_w`/`thermal_output_w`, the mode from the
        // checkpointed `operating_mode` (the pair the step published was
        // guard-valid, and the checkpoint carries both faces), the
        // setpoint from the restored thermostat state (the same
        // `effective_setpoints` the step reads, now reflecting the
        // restored `runtime_setpoints`). The reactive ZIP power is not
        // checkpointed and publishes as 0. `CoreOutput::default()` (all
        // fields `None`) violates the presence rules for every declared
        // capability (ELECTRIC/REACTIVE/HAS_MODE/THERMAL/HAS_SETPOINT) —
        // the restore contract is that a checkpoint restores a state
        // `validate_core_contract` accepts.
        let active_setpoint_c = self.hvac.effective_setpoints().heating_c;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(decoded.electric_w.max(0.0))),
                reactive_power_var: Some(0.0),
                fuel_w: None,
                thermal_output_w: Some(decoded.thermal_output_w),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(decoded.operating_mode),
                soc: None,
                speed_index: None,
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        if apply_simple_mode_override_and_dr(
            &mut self.mode_override,
            &mut self.dr_level,
            &mut self.dr_duration_remaining_s,
            &mut self.hvac.control_forced_off,
            signal,
            "Electric Boiler",
        )? {
            return Ok(());
        }
        self.hvac.apply_control_signal(signal)?;
        let forced_off =
            simple_heating_ideal_forced_off(&self.hvac, self.mode_override, self.dr_level);
        apply_simple_heating_ideal_capacity_control(
            &mut self.hvac,
            signal,
            self.rated_capacity_w,
            forced_off,
            self.mode_override,
        );
        Ok(())
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        if !self.use_ideal {
            return None;
        }
        let setpoint = self.hvac.effective_setpoints().heating_c;
        self.hvac.config.zone_id.map(|zone| (zone, setpoint))
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        preview_simple_heating_call(
            &self.hvac,
            env,
            self.electrical_bus_id(),
            self.mode_override,
            self.dr_level,
            self.rated_capacity_w,
            SimpleHeatingPreviewInputs::ductless(),
        )
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        _target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        let forced_off =
            simple_heating_ideal_forced_off(&self.hvac, self.mode_override, self.dr_level)
                || simple_heating_forced_off(
                    &self.hvac,
                    env,
                    self.electrical_bus_id(),
                    self.mode_override,
                    self.dr_level,
                );
        !forced_off
            && simple_heating_ideal_capacity_has_delivery(
                &self.hvac,
                self.use_ideal,
                self.rated_capacity_w,
                solved_capacity_w,
                self.mode_override,
            )
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "rated_capacity_w",
                self.rated_capacity_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "efficiency",
                1.0 / self.eir,
                hares_types::Unit::Fraction,
            ),
            hares_types::ResolvedParameter::new(
                "rated_eir",
                self.eir,
                hares_types::Unit::Dimensionless,
            ),
        ]
    }
}

impl GasBoiler {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        let loop_id = loop_id_from_config(&config, &["loop_id", "hydronic_loop_id"]);
        let fuel_type = combustion_fuel_from_config(&config);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed("Gas Boiler"),
            zone,
            fuel: fuel_type,
            stage: ExecutionStage::Thermal,
            control_capabilities: ControlCapabilities::THERMAL_SETPOINT
                | ControlCapabilities::THERMAL_SETPOINT_DELTA
                | ControlCapabilities::IDEAL_CAPACITY
                | ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::DEMAND_RESPONSE
                | ControlCapabilities::NON_HVAC_ZONE_INPUT,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::FUEL
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_MODE
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_SETPOINT,
            telemetry_fields: gas_boiler_telemetry_fields(),
            zone_type: None,
        };

        Self {
            descriptor,
            ports: served_zone_ports(
                &[PortDeclaration::fuel(), PortDeclaration::electrical()],
                zone,
                false,
            )
            .into_iter()
            .chain([declared_fluid_port(loop_id)])
            .collect(),
            telemetry: gas_boiler_default_telemetry(),
            core_output: CoreOutput::default(),
            hvac: HvacEquipment::new(HvacEquipmentType::Boiler, zone),
            rated_capacity_w: 0.0,
            loop_id,
            fluid_type: FluidType::Water,
            flow_rate_kg_s: 0.0,
            default_return_temp_c: DEFAULT_RETURN_TEMP_C,
            outlet_temp_c: DEFAULT_CONDENSING_OUTLET_TEMP_C,
            fuel_type,
            eir_max: 1.0 / DEFAULT_GAS_BOILER_AFUE,
            pump_w: 0.0,
            condensing: false,
            flue_loss_fraction: DEFAULT_GAS_BOILER_FLUE_LOSS_FRACTION,
            condensing_eir_coeffs: DEFAULT_CONDENSING_EIR_COEFFS,
            non_condensing_eir_coeffs: DEFAULT_NON_CONDENSING_EIR_COEFFS,
            operating_mode: OperatingMode::Off,
            run_time_s: 0.0,
            use_ideal: false,
            mode_override: None,
            dr_level: DRLevel::Normal,
            dr_duration_remaining_s: None,
            fluid_payload_seen: false,
            fluid_payload_absences: 0,
            fluid_absence_warned: false,
            warnings: Vec::new(),
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            telemetry_caches: BoilerTelemetryCaches::default(),
        }
    }

    fn current_eir(&self, plr: f64, t_in_c: f64) -> crate::Result<f64> {
        let curve = if self.condensing {
            let c = self.condensing_eir_coeffs;
            c[0] + c[1] * plr
                + c[2] * plr * plr
                + c[3] * t_in_c
                + c[4] * t_in_c * t_in_c
                + c[5] * plr * t_in_c
        } else {
            let c = self.non_condensing_eir_coeffs;
            let t_out = self.outlet_temp_c;
            c[0] + c[1] * plr
                + c[2] * plr * plr
                + c[3] * t_out
                + c[4] * t_out * t_out
                + c[5] * plr * t_out
                + c[6] * plr * plr * plr
                + c[7] * t_out * t_out * t_out
                + c[8] * plr * plr * t_out
                + c[9] * plr * t_out * t_out
        };
        if curve <= 0.0 || !curve.is_finite() {
            return Err(HaresError::Equipment(format!(
                "invalid Gas Boiler polynomial output: {curve}"
            )));
        }
        Ok(self.eir_max / curve)
    }
}

impl Equipment for GasBoiler {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.hvac.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
        Some(self.hvac.uses_load_to_setpoint_control())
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

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.hvac.reset_stochastic_state();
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
        BOILER_CHECKPOINT_VERSION
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        Some(self.hvac.hvac_controller())
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        prepare_simple_hvac_controller_update(&self.hvac, &self.descriptor, update)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        apply_simple_hvac_controller_update(&mut self.hvac, &self.descriptor, update)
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
        let typed = require_typed_with_source_context::<GasBoilerConfig>(config, "Gas Boiler")?;
        self.loop_id = Some(require_loop_id(typed.loop_id, "Gas Boiler", &config.name)?);
        self.hvac.init(config, env)?;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        typed.validate()?;
        self.rated_capacity_w = typed.capacity_w.max(0.0);
        self.fuel_type = typed.fuel_type;
        self.descriptor.fuel = self.fuel_type;
        self.fluid_type = typed.fluid_type;
        self.flow_rate_kg_s = typed.flow_rate_kg_s.max(0.0);
        self.default_return_temp_c = typed.return_temp_c;
        self.pump_w = typed.fan_power_w.unwrap_or(0.0);
        let fuel_efficiency = typed.afue;
        // Condensing mode inferred from AFUE > 0.90 (OCHRE convention).
        // The typed config also carries `condensing: bool` (set by resolver) for
        // explicit override and round-trip fidelity; the runtime computation from
        // AFUE guarantees correctness regardless of config source.
        self.condensing = typed.condensing || fuel_efficiency > 0.9;
        self.flue_loss_fraction = typed.flue_loss_fraction;
        self.outlet_temp_c = if self.condensing {
            DEFAULT_CONDENSING_OUTLET_TEMP_C
        } else {
            DEFAULT_NON_CONDENSING_OUTLET_TEMP_C
        };
        self.eir_max = 1.0 / fuel_efficiency;
        self.condensing_eir_coeffs = DEFAULT_CONDENSING_EIR_COEFFS;
        self.non_condensing_eir_coeffs = DEFAULT_NON_CONDENSING_EIR_COEFFS;
        self.hvac.config.eir_by_stage = vec![self.eir_max];
        self.hvac.config.heating_capacities_w = vec![self.rated_capacity_w];
        self.hvac.update_zone_heat_fractions()?;
        self.hvac.rebuild_thermal_ports(&mut self.ports, false);
        self.descriptor.zone = self.hvac.config.zone_id;
        // The fluid port's declared loop id and fluid type follow the
        // configuration: rebuild_thermal_ports pushes the thermal ports to
        // the end of the vector, so the fluid port is located by type, not
        // by index. A glycol boiler declares a glycol loop, and a shared
        // loop with a water port is the conflicting-type construction error.
        for port in &mut self.ports {
            if port.port_type == hares_types::PortType::Fluid {
                port.loop_id = self.loop_id;
                port.fluid_type = Some(self.fluid_type);
            }
        }
        self.operating_mode = OperatingMode::Off;
        self.run_time_s = 0.0;
        self.fluid_payload_seen = false;
        self.fluid_payload_absences = 0;
        self.fluid_absence_warned = false;
        self.warnings.clear();
        self.telemetry = gas_boiler_default_telemetry();
        register_ebm_telemetry_keys(&mut self.telemetry);
        self.core_output = CoreOutput::default();
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.use_ideal = self.hvac.use_ideal_capacity(env);
        let bus_id = self.electrical_bus_id();
        prepare_heating_control(
            &mut self.hvac,
            env,
            bus_id,
            self.mode_override,
            self.dr_level,
            &self.descriptor.name,
        );
        self.hvac.control_forced_off =
            simple_heating_forced_off(&self.hvac, env, bus_id, self.mode_override, self.dr_level);
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        // A failed preparation pass fails this control pass closed: the error
        // stays parked for `step()` to take, and no schedule or FSM state
        // moves.
        if self.hvac.has_control_error() {
            self.hvac.clear_control_preparation();
            self.hvac.runtime.duty_cycle = 0.0;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }
        self.use_ideal = self.hvac.use_ideal_capacity(env);
        // Grid outage: a de-energized bus removes supply power for the
        // elements/burner controls and the blower/circulator, so the unit
        // cannot run (and cannot deliver heat) regardless of thermostat
        // calls or overrides. Gated before override handling; islanded
        // (battery/generator-backed) homes keep an energized bus and are
        // not affected. See docs/outage-behavior.md.
        let bus_id = self.electrical_bus_id();
        self.hvac.control_forced_off =
            simple_heating_forced_off(&self.hvac, env, bus_id, self.mode_override, self.dr_level);
        if outage_forces_off(&mut self.hvac, env, bus_id)
            || unavailable_period_forces_off(&mut self.hvac, env, true, false)
        {
            self.hvac.clear_control_preparation();
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }
        if let Some(mode) = apply_simple_mode_override_in_control(
            &mut self.hvac,
            &mut self.mode_override,
            self.dr_level,
            "Gas Boiler",
            env,
        ) {
            resolve_setpoints_for_control_shortcut(&mut self.hvac, env);
            self.operating_mode = mode;
            return mode;
        }
        self.operating_mode =
            match update_heating_control(&mut self.hvac, env, &self.descriptor.name) {
                Ok(mode) => mode,
                Err(err) => {
                    self.hvac.record_control_error(err);
                    OperatingMode::Off
                }
            };
        self.operating_mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.hvac.runtime.ideal_capacity_request_w = None;
        self.hvac.control_forced_off = false;
        if let Some(err) = self.hvac.take_control_error() {
            return Err(err);
        }
        let plr = self.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
        let pump_plr = plr;
        // The declared load fraction no longer scales the served surface; the
        // sequential allocator sets the control request and a zero fraction
        // is held in `Standby` by the control pass.
        let thermal_output_w = self.rated_capacity_w * plr;
        let loop_id = bound_loop_id(self.loop_id, "Gas Boiler", &self.descriptor.name)?;
        let payload_was_seen = self.fluid_payload_seen;
        let return_temp_read = loop_return_temp_c(
            env,
            loop_id,
            "Gas Boiler",
            &self.descriptor.name,
            &mut self.fluid_payload_seen,
        )?;
        let return_temp_c = match return_temp_read {
            Some(temp) => temp,
            None => {
                // The fluid domain published no payload: the configured
                // return temperature covers the step. Before the first
                // publish that is the escape's whole contract (the first
                // step runs before the envelope's first resolve); after
                // it, the absence is a degradation: counted in the run's
                // health, and warned once per run with the detail (the
                // once-per-run pattern keeps a payload starved for the
                // rest of a run from flooding the warning log and the
                // tracing with a line per step).
                if payload_was_seen {
                    self.fluid_payload_absences += 1;
                    if !self.fluid_absence_warned {
                        self.fluid_absence_warned = true;
                        let message = format!(
                            "Gas Boiler '{}': the fluid domain published no payload \
                             this step; the return temperature of loop {loop_id:?} reads \
                             from the configured return temperature until the fluid \
                             domain publishes again; further absent-payload steps are \
                             counted silently in the run health's fluid_payload_absences",
                            self.descriptor.name
                        );
                        tracing::warn!(
                            equipment = %self.descriptor.name,
                            loop_id = ?loop_id,
                            "{message}"
                        );
                        self.warnings
                            .push(Warning::new(self.descriptor.name.clone(), message));
                    }
                }
                self.default_return_temp_c
            }
        };
        // Condensing EIR polynomial uses zone air temperature (OCHRE HVAC.py:651:
        // t_in = self.zone.temperature), not return water temperature.
        let zone_temp_c = lookup_zone(env, self.hvac.config.served_zone()?)?.temperature_c;
        let eir = if thermal_output_w > 0.0 {
            self.current_eir(plr, zone_temp_c)?
        } else {
            self.eir_max
        };
        let fuel_input_w = thermal_output_w * eir;

        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the circulation pump motor's draw evaluates the
        // unit row (the pump-motor row) at the ACTUAL bus voltage. The
        // fuel-side heat is voltage invariant.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        // The pump draws its PLR-scaled share; voltage response multiplies
        // that draw.
        let electric_w = if thermal_output_w > 0.0 {
            self.pump_w * pump_plr * self.zip.deep_sag_real_multiplier(bus_voltage_pu)
        } else {
            0.0
        };
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step. The burner controls and circulation pump
        // are electric, so fuel, delivered heat, and pump power all run for
        // that fraction, matching the dead-bus force-off contract.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(electric_w);
        let thermal_output_w = availability.served(thermal_output_w);
        let fuel_input_w = availability.served(fuel_input_w);
        let electric_w = availability.served(electric_w);
        let cp_used = cp_j_kg_k(self.fluid_type);
        let supply_temp_c = if self.flow_rate_kg_s > 0.0 {
            return_temp_c + thermal_output_w / (self.flow_rate_kg_s * cp_used)
        } else {
            return_temp_c
        };
        let ebm_window = step_equivalent_battery(&self.hvac, env)?;

        if fuel_input_w > 0.0 {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type: self.fuel_type,
                consumption_w: fuel_input_w,
            })?;
        }
        let reactive_power_var =
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, electric_w, bus_voltage_pu);
        if electric_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (electric_w),
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }
        if thermal_output_w > 0.0 {
            ports.accumulate(&PortContribution::Fluid {
                loop_id,
                flow_rate_kg_s: self.flow_rate_kg_s,
                supply_temp_c,
                return_temp_c,
                fluid_type: self.fluid_type,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;
            self.hvac.write_zone_thermal_contributions(
                ports,
                thermal_output_w,
                0.0,
                ThermalCategory::HvacHeating,
            )?;
        }

        // Combustion loss split: the residual (fuel input minus useful thermal
        // output) leaves the cabinet through the flue (outdoors) and the
        // jacket (the zone). Only the jacket share is zone heat; routing the
        // whole residual to the zone would manufacture free heat from the
        // flue. The pump's electric dissipation joins the jacket share. For
        // condensing boilers (EIR < 1) the residual floors at zero -- the
        // extra output comes from latent heat recovery, not from the room.
        let (jacket_share_w, _flue_outdoor_w) = crate::combustion::combustion_loss_split(
            fuel_input_w,
            thermal_output_w,
            self.flue_loss_fraction,
            1.0 - self.flue_loss_fraction,
        )?;
        let jacket_loss_w = jacket_share_w + electric_w;
        if let Some(zone) = self.descriptor.zone
            && jacket_loss_w > 0.0
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: jacket_loss_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::JacketLoss,
            })?;
        }
        if thermal_output_w > 0.0 {
            self.run_time_s += dt.as_secs_f64();
        }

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
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            fuel_input_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.thermal_output_w,
            tk::THERMAL_OUTPUT_W,
            thermal_output_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.jacket_loss_w,
            tk::JACKET_LOSS_W,
            jacket_loss_w,
        );
        self.telemetry
            .set_existing_cached(&mut self.telemetry_caches.eir, tk::EIR, eir);
        // The runtime fraction and the part-load ratio coincide for a fuel
        // boiler: it delivers `plr` of rated for the whole step and burns for
        // that fraction (EnergyPlus HeatingCoils.cc:1873).
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_fraction,
            tk::RUNTIME_FRACTION,
            plr,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.part_load_ratio,
            tk::PART_LOAD_RATIO,
            plr,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.boiler_cp_used_j_kg_k,
            tk::BOILER_CP_USED_J_KG_K,
            cp_used,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.supply_temp_c,
            tk::SUPPLY_TEMP_C,
            supply_temp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.return_temp_c,
            tk::RETURN_TEMP_C,
            return_temp_c,
        );
        let has_nonzero_flow = electric_w > 0.0 || fuel_input_w > 0.0 || thermal_output_w != 0.0;
        self.operating_mode = self
            .operating_mode
            .resolve_idle(has_nonzero_flow, Some(thermal_output_w));
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.operating_mode.as_code(),
        );
        let sp = self.hvac.effective_setpoints();
        // Heating-only equipment: setpoint_c is always the heating setpoint (per
        // validate_core_contract requirement that HAS_SETPOINT => setpoint_c is Some).
        let active_setpoint_c = sp.heating_c;
        write_ebm_telemetry(
            ebm_window,
            thermal_output_w,
            &mut self.telemetry,
            &mut self.telemetry_caches.helpers,
        )?;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_w.max(0.0))),
                reactive_power_var: Some(reactive_power_var),
                fuel_w: Some(FuelPower {
                    fuel_type: self.fuel_type,
                    consumption_w: fuel_input_w.max(0.0),
                }),
                thermal_output_w: Some(thermal_output_w),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.operating_mode),
                soc: None,
                speed_index: None,
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance::default(),
        };
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heating_setpoint_c,
            tk::HEATING_SETPOINT_C,
            active_setpoint_c,
        );
        advance_simple_heating_dr_duration(
            &mut self.hvac,
            &mut self.dr_level,
            &mut self.dr_duration_remaining_s,
            dt,
        );

        Ok(())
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
        Some(simple_heating_setpoint_state(&self.hvac, self.dr_level))
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        EquipmentHealthCounts {
            curve_index_clamps: 0,
            fluid_payload_absences: std::mem::take(&mut self.fluid_payload_absences),
            cross_tier_deadband_events: self.hvac.take_cross_tier_deadband_count(),
            ideal_capacity_unsolved_steps: 0,
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
        self.hvac.take_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::continuity::capture(
            &self.hvac.thermostat_fsm,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating),
        ))
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        super::continuity::apply_and_publish(
            super::continuity::ContinuityOwner::HvacEquipment(&mut self.hvac),
            state,
            &self.descriptor,
            hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating),
            &mut self.core_output,
            &mut self.telemetry,
            |fsm, _| {
                self.operating_mode = OperatingMode::Off;
                self.run_time_s = 0.0;
                self.use_ideal = false;
                self.mode_override = None;
                self.dr_level = DRLevel::Normal;
                self.dr_duration_remaining_s = None;
                self.fluid_payload_seen = false;
                fsm.effective_setpoints().heating_c
            },
        )
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &BoilerState {
                mode: self.hvac.thermostat_fsm.mode,
                duty_cycle: self.hvac.runtime.duty_cycle,
                last_mode_switch_at: self.hvac.thermostat_fsm.last_mode_switch_at,
                runtime_setpoints: self.hvac.thermostat_fsm.runtime_setpoints,
                thermostat_hysteresis_c: self.hvac.thermostat_fsm.thermostat.hysteresis_c,
                controller: simple_hvac_controller_snapshot(&self.hvac),
                operating_mode: self.operating_mode,
                run_time_s: self.run_time_s,
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                // The gas boiler's electric draw is its pump alone (a single
                // row): the premise aggregate's un-scale needs no assembled
                // base, so the checkpoint stores none.
                last_nominal_draw_w: None,
                fuel_input_w: self.telemetry.get(tk::FUEL_INPUT_W).unwrap_or(0.0),
                thermal_output_w: self.telemetry.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                eir: self.telemetry.get(tk::EIR).unwrap_or(self.eir_max),
                supply_temp_c: self.telemetry.get(tk::SUPPLY_TEMP_C).unwrap_or(0.0),
                return_temp_c: self.telemetry.get(tk::RETURN_TEMP_C).unwrap_or(0.0),
                mode_override: self.mode_override,
                dr_level: self.dr_level,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                fluid_payload_seen: self.fluid_payload_seen,
            },
            Self::checkpoint_version(),
            "GasBoiler",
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
        crate::serial::rollback_core_snapshot(state, "GasBoiler", self.descriptor().id, |snap| {
            let force_ideal_capacity = snap.extra_bool("GasBoiler", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.hvac.force_ideal_capacity = force_ideal_capacity;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: BoilerState = load_versioned(
            state,
            Self::checkpoint_version(),
            "GasBoiler",
            self.descriptor().id,
        )?;
        let supports_remote_dr = self
            .descriptor
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE);
        validate_checkpointed_simple_heating_controller(
            &decoded.controller,
            decoded.dr_duration_remaining_s,
            supports_remote_dr,
            self.descriptor.equipment_type.as_ref(),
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
        self.hvac.controller = decoded.controller.metadata();
        self.hvac.thermostat_fsm.mode = decoded.mode;
        self.hvac.runtime.duty_cycle = decoded.duty_cycle;
        self.hvac.thermostat_fsm.last_mode_switch_at = decoded.last_mode_switch_at;
        self.hvac.thermostat_fsm.runtime_setpoints = decoded.runtime_setpoints;
        self.operating_mode = decoded.operating_mode;
        self.run_time_s = decoded.run_time_s;
        self.mode_override = decoded.mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        self.fluid_payload_seen = decoded.fluid_payload_seen;
        // Transient control state is not checkpointed: a restored unit must
        // resolve its own current-step schedules without retaining the
        // replaced run's preparation marker or parked error.
        self.hvac.clear_control_preparation();
        // `set_mode` records both timestamps together, so the persisted
        // switch time also restores the min-on/min-off clock's start.
        self.hvac.thermostat_fsm.mode_start_at = decoded.last_mode_switch_at;
        let _ = self.hvac.take_control_error();
        self.hvac.runtime.ideal_capacity_request_w = None;
        self.hvac.control_forced_off = false;

        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry
            .insert(tk::FUEL_INPUT_W, decoded.fuel_input_w);
        self.telemetry
            .insert(tk::THERMAL_OUTPUT_W, decoded.thermal_output_w);
        self.telemetry.insert(tk::EIR, decoded.eir);
        self.telemetry
            .insert(tk::SUPPLY_TEMP_C, decoded.supply_temp_c);
        self.telemetry
            .insert(tk::RETURN_TEMP_C, decoded.return_temp_c);
        self.telemetry
            .insert(tk::OPERATING_MODE, decoded.operating_mode.as_code());
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the gas step's own literal (fuel arm
        // included): the flows from the checkpointed
        // `electric_w`/`thermal_output_w`/`fuel_input_w`, the mode from
        // the checkpointed `operating_mode`, the setpoint from the
        // restored thermostat state. The reactive ZIP power is not
        // checkpointed and publishes as 0. Same restore contract as the
        // electric boiler — `CoreOutput::default()` violates the
        // presence rules for every declared capability
        // (ELECTRIC/FUEL/REACTIVE/HAS_MODE/THERMAL/HAS_SETPOINT).
        let active_setpoint_c = self.hvac.effective_setpoints().heating_c;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(decoded.electric_w.max(0.0))),
                reactive_power_var: Some(0.0),
                fuel_w: Some(FuelPower {
                    fuel_type: self.fuel_type,
                    consumption_w: decoded.fuel_input_w.max(0.0),
                }),
                thermal_output_w: Some(decoded.thermal_output_w),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(decoded.operating_mode),
                soc: None,
                speed_index: None,
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        if apply_simple_mode_override_and_dr(
            &mut self.mode_override,
            &mut self.dr_level,
            &mut self.dr_duration_remaining_s,
            &mut self.hvac.control_forced_off,
            signal,
            "Gas Boiler",
        )? {
            return Ok(());
        }
        self.hvac.apply_control_signal(signal)?;
        let forced_off =
            simple_heating_ideal_forced_off(&self.hvac, self.mode_override, self.dr_level);
        apply_simple_heating_ideal_capacity_control(
            &mut self.hvac,
            signal,
            self.rated_capacity_w,
            forced_off,
            self.mode_override,
        );
        Ok(())
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        if !self.use_ideal {
            return None;
        }
        let setpoint = self.hvac.effective_setpoints().heating_c;
        self.hvac.config.zone_id.map(|zone| (zone, setpoint))
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        preview_simple_heating_call(
            &self.hvac,
            env,
            self.electrical_bus_id(),
            self.mode_override,
            self.dr_level,
            self.rated_capacity_w,
            SimpleHeatingPreviewInputs::ductless(),
        )
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        _target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        let forced_off =
            simple_heating_ideal_forced_off(&self.hvac, self.mode_override, self.dr_level)
                || simple_heating_forced_off(
                    &self.hvac,
                    env,
                    self.electrical_bus_id(),
                    self.mode_override,
                    self.dr_level,
                );
        !forced_off
            && simple_heating_ideal_capacity_has_delivery(
                &self.hvac,
                self.use_ideal,
                self.rated_capacity_w,
                solved_capacity_w,
                self.mode_override,
            )
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "rated_capacity_w",
                self.rated_capacity_w,
                hares_types::Unit::Watt,
            ),
            // The stored form is the EIR (1/AFUE); both faces of the same
            // resolved parameter, reported so a consumer reads either.
            hares_types::ResolvedParameter::new(
                "afue",
                1.0 / self.eir_max,
                hares_types::Unit::Fraction,
            ),
            hares_types::ResolvedParameter::new(
                "rated_eir",
                self.eir_max,
                hares_types::Unit::Dimensionless,
            ),
        ]
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Electric Boiler",
        Box::new(|config| Box::new(ElectricBoiler::new(config))),
    );
    registry.register(
        "Gas Boiler",
        Box::new(|config| Box::new(GasBoiler::new(config))),
    );
}

/// A boiler's water-side port as `new` declares it: bound to the config's
/// loop id when the config carries one, and unbound otherwise until `init`
/// binds it or fails.
fn declared_fluid_port(loop_id: Option<LoopId>) -> PortDeclaration {
    PortDeclaration {
        port_type: hares_types::PortType::Fluid,
        zone: None,
        loop_id,
        domain_id: None,
        fluid_type: Some(FluidType::Water),
        fluid_node_id: None,
        electrical_bus_id: None,
    }
}

/// The loop `init` bound; stepping a boiler whose init did not bind one is
/// an error rather than a step on a stand-in loop.
fn bound_loop_id(loop_id: Option<LoopId>, kind: &str, name: &str) -> crate::Result<LoopId> {
    loop_id.ok_or_else(|| {
        HaresError::Equipment(format!(
            "{kind} '{name}' stepped with no fluid loop bound: init did not run or failed"
        ))
    })
}

/// The bound loop's mean return temperature from the fluid domain's payload.
///
/// `payload_seen` tracks whether the fluid domain has published a payload
/// this run and is set to true the moment a payload is present. A payload
/// that does not decode, or a decoded payload that does not carry the bound
/// loop, is an error naming the boiler and the loop: corrupt fluid state is
/// not the absence of fluid state. The absence itself is the caller's
/// `None`: silent before the first publish (the configured return
/// temperature covers the first step, before the envelope's first resolve),
/// a logged and counted degradation after it.
fn loop_return_temp_c(
    env: &EnvironmentState,
    loop_id: LoopId,
    kind: &str,
    name: &str,
    payload_seen: &mut bool,
) -> crate::Result<Option<f64>> {
    let Some(payload) = env
        .domains
        .fluid
        .get()
        .and_then(|d| d.custom_payload.as_ref())
    else {
        return Ok(None);
    };
    *payload_seen = true;
    let return_temp =
        FluidDomainPayload::mean_return_temp_c_for(payload, loop_id).map_err(|err| {
            HaresError::Equipment(format!(
                "{kind} '{name}': the fluid domain's payload does not decode, so the \
             return temperature of loop {loop_id:?} cannot be read: {err}; corrupt \
             fluid state is not the absence of fluid state"
            ))
        })?;
    return_temp.map(Some).ok_or_else(|| {
        HaresError::Equipment(format!(
            "{kind} '{name}': the decoded fluid state carries no loop \
             {loop_id:?}; the fluid domain must carry a state for every \
             declared loop"
        ))
    })
}

fn electric_boiler_default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(10);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::PUMP_POWER_KW, 0.0);
    telemetry.insert(tk::THERMAL_OUTPUT_W, 0.0);
    telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
    telemetry.insert(tk::PART_LOAD_RATIO, 0.0);
    telemetry.insert(tk::BOILER_CP_USED_J_KG_K, cp_j_kg_k(FluidType::Water));
    telemetry.insert(tk::SUPPLY_TEMP_C, 0.0);
    telemetry.insert(tk::RETURN_TEMP_C, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::COOLING_SETPOINT_C, 0.0);
    telemetry
}

fn gas_boiler_default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(12);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::FUEL_INPUT_W, 0.0);
    telemetry.insert(tk::THERMAL_OUTPUT_W, 0.0);
    telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
    telemetry.insert(tk::PART_LOAD_RATIO, 0.0);
    telemetry.insert(tk::JACKET_LOSS_W, 0.0);
    telemetry.insert(tk::EIR, 0.0);
    telemetry.insert(tk::BOILER_CP_USED_J_KG_K, cp_j_kg_k(FluidType::Water));
    telemetry.insert(tk::SUPPLY_TEMP_C, 0.0);
    telemetry.insert(tk::RETURN_TEMP_C, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::COOLING_SETPOINT_C, 0.0);
    telemetry
}

fn setpoint_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::temp_c(
            tk::HEATING_SETPOINT_C,
            "Active heating setpoint from thermostat schedule",
        ),
        TelemetryField::temp_c(
            tk::COOLING_SETPOINT_C,
            "Active cooling setpoint from thermostat schedule",
        ),
    ]
}

fn electric_boiler_telemetry_fields() -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::power_kw(
            tk::ELECTRIC_KW,
            "Electric boiler active power draw (element + circulation pump)",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::power_kw(tk::PUMP_POWER_KW, "Hydronic circulation pump electric draw"),
        TelemetryField::ratio(
            tk::RUNTIME_FRACTION,
            "Fraction of the step the element runs (equals the part-load ratio)",
        )
        .not_nullable(),
        TelemetryField::ratio(
            tk::PART_LOAD_RATIO,
            "Delivered capacity as a fraction of rated",
        ),
        TelemetryField::power_w(
            tk::THERMAL_OUTPUT_W,
            "Thermal output transferred to hydronic loop",
        ),
        TelemetryField::flow_mean(
            tk::BOILER_CP_USED_J_KG_K,
            hares_types::Unit::JoulePerKilogramKelvin,
            "Effective specific heat used in supply temperature calculation",
        ),
        TelemetryField::temp_c(tk::SUPPLY_TEMP_C, "Fluid supply temperature"),
        TelemetryField::temp_c(tk::RETURN_TEMP_C, "Fluid return temperature"),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 1=Heating",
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
    ];
    fields.extend(setpoint_telemetry_fields());
    fields
}

fn gas_boiler_telemetry_fields() -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::power_kw(
            tk::ELECTRIC_KW,
            "Gas boiler auxiliary electrical draw (pump/fan)",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::power_w(tk::FUEL_INPUT_W, "Gas boiler fuel input power"),
        TelemetryField::ratio(
            tk::RUNTIME_FRACTION,
            "Fraction of the step the burner runs (equals the part-load ratio)",
        )
        .not_nullable(),
        TelemetryField::ratio(
            tk::PART_LOAD_RATIO,
            "Delivered capacity as a fraction of rated",
        ),
        TelemetryField::power_w(
            tk::THERMAL_OUTPUT_W,
            "Thermal output transferred to hydronic loop",
        ),
        TelemetryField::power_w(
            tk::JACKET_LOSS_W,
            "Jacket heat loss to zone (fuel_input - thermal_output)",
        ),
        TelemetryField::ratio(
            tk::EIR,
            "Instantaneous energy-input ratio after polynomial adjustment",
        ),
        TelemetryField::flow_mean(
            tk::BOILER_CP_USED_J_KG_K,
            hares_types::Unit::JoulePerKilogramKelvin,
            "Effective specific heat used in supply temperature calculation",
        ),
        TelemetryField::temp_c(tk::SUPPLY_TEMP_C, "Fluid supply temperature"),
        TelemetryField::temp_c(tk::RETURN_TEMP_C, "Fluid return temperature"),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 1=Heating",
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
    ];
    fields.extend(setpoint_telemetry_fields());
    fields
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_physics::constants::cp_j_kg_k;
    use hares_types::{BoundaryPolicy, ScheduleSource};
    use hares_types::{
        BusId, ControlSignal, CoreCapabilities, DRLevel, DomainUpdate, EnvironmentState,
        ExecutionStage, FLUID, FluidDomainPayload, FluidLoopState, FluidType, FuelType, GridState,
        HaresError, HvacControllerSnapshot, HvacControllerUpdate, LoopId, OperatingMode, PortSlots,
        SubBusGridState, ThermalAccumulator, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::{
        BOILER_CHECKPOINT_VERSION, BoilerState, DEFAULT_CONDENSING_EIR_COEFFS,
        DEFAULT_GAS_BOILER_FLUE_LOSS_FRACTION, DEFAULT_NON_CONDENSING_EIR_COEFFS,
        DEFAULT_RETURN_TEMP_C, ElectricBoiler, GasBoiler, ThermostatMode,
    };

    /// The per-fluid cp table must be positive and finite for every fluid
    /// type (exhaustive match: a fluid type without a cp cannot compile).
    /// Replaced the gated per-step asserts in both boiler step paths.
    #[test]
    fn cp_table_positive_and_finite_for_every_fluid_type() {
        for fluid_type in [FluidType::Water, FluidType::Glycol, FluidType::Refrigerant] {
            let cp = cp_j_kg_k(fluid_type);
            assert!(
                cp > 0.0 && cp.is_finite(),
                "{fluid_type:?}: cp must be positive and finite, got {cp}"
            );
        }
    }
    use crate::hvac::heating_config::{ElectricBoilerConfig, GasBoilerConfig};
    use crate::hvac::thermostat::RuntimeSetpointOverride;
    use crate::{
        Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned,
    };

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
                outdoor_temp_c: 8.3,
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
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn eb_config(capacity_w: f64, eir: f64) -> EquipmentConfig {
        eb_config_with_fraction(capacity_w, eir, None, None)
    }

    fn eb_config_with_fraction(
        capacity_w: f64,
        eir: f64,
        fraction_load_served: Option<f64>,
        pump_power_w: Option<f64>,
    ) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "EB".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                eir,
                capacity_w,
                fan_power_w: pump_power_w,
                fraction_load_served,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap()
    }

    fn gb_config(capacity_w: f64, afue: f64) -> EquipmentConfig {
        gb_config_with_fraction(capacity_w, afue, None, None)
    }

    fn gb_config_with_fraction(
        capacity_w: f64,
        afue: f64,
        fraction_load_served: Option<f64>,
        pump_power_w: Option<f64>,
    ) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "GB".to_string(),
            "Gas Boiler".to_string(),
            GasBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                afue,
                capacity_w,
                fan_power_w: pump_power_w,
                fraction_load_served,
                ..GasBoilerConfig::default()
            },
        )
        .unwrap()
    }

    /// A malformed `setpoint.heating_setpoint_source` fails each boiler init
    /// through the contextual source parser, naming the equipment, key,
    /// received value, and serde error, rather than the generic whole-config
    /// deserialization error the typed boundary would raise first.
    #[test]
    fn boilers_init_reject_a_malformed_setpoint_source_with_their_config_context() {
        macro_rules! assert_malformed_source {
            ($label:literal, $config:expr, $new:expr) => {{
                let mut cfg = $config;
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
                let mut eq = $new(cfg.clone());
                let err = eq
                    .init(&cfg, &env(18.0))
                    .expect_err("a malformed setpoint source must fail init");
                let message = err.to_string();
                assert!(
                    message.contains(concat!($label, ": heating_setpoint_source")),
                    "the error names the equipment and config key: {message}"
                );
                assert!(
                    message.contains("\"weekday\"")
                        && message.contains("typo_field")
                        && message.contains("unknown field"),
                    "the error carries the received value and serde failure: {message}"
                );
            }};
        }
        assert_malformed_source!("EB", eb_config(5_000.0, 1.0), ElectricBoiler::new);
        assert_malformed_source!("GB", gb_config(5_000.0, 0.9), GasBoiler::new);
    }

    /// A non-positive `eir` fails the electric boiler init closed through the
    /// typed config validator, naming the field, rather than reaching physics.
    #[test]
    fn electric_boiler_init_rejects_non_positive_eir() {
        for eir in [0.0_f64, -1.0] {
            let cfg = eb_config(5_000.0, eir);
            let mut eq = ElectricBoiler::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(18.0))
                .expect_err("a non-positive eir must fail init");
            assert!(
                err.to_string().contains("eir"),
                "the error names eir: {err}"
            );
        }
    }

    /// Boilers are heating-side equipment, so their construction classifies
    /// them as `HvacEquipmentType::Boiler` (not `Other`, which the load-fraction
    /// resolution treats as cooling-side).
    #[test]
    fn boilers_construct_with_the_boiler_equipment_type() {
        use crate::hvac::hvac_core::HvacEquipmentType;

        let electric = ElectricBoiler::new(eb_config(5_000.0, 1.0));
        assert_eq!(
            electric.hvac.config.equipment_type,
            HvacEquipmentType::Boiler,
            "electric boiler must classify as heating-side Boiler equipment"
        );

        let gas = GasBoiler::new(gb_config(5_000.0, 0.9));
        assert_eq!(
            gas.hvac.config.equipment_type,
            HvacEquipmentType::Boiler,
            "gas boiler must classify as heating-side Boiler equipment"
        );
        assert!(gas.hvac.config.equipment_type.is_heating());
    }

    /// A boiler built with no loop id is a construction error naming the
    /// boiler: every resolved boiler carries the loop id its wiring or loop
    /// allocation assigned, so a `None` reached init only if that channel
    /// dropped it.
    #[test]
    fn boiler_without_loop_id_is_a_construction_error() {
        let env = env(18.0);

        let electric_cfg = EquipmentConfig::from_typed(
            "Electric Boiler".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: None,
                eir: 1.0,
                capacity_w: 5_000.0,
                ..ElectricBoilerConfig::default()
            },
        )
        .expect("the config builds");
        let mut electric = ElectricBoiler::new(electric_cfg.clone());
        let electric_err = electric
            .init(&electric_cfg, &env)
            .expect_err("a boiler with no loop id fails init");
        assert!(
            electric_err.to_string().contains("Electric Boiler"),
            "the error names the boiler: {electric_err}"
        );

        let gas_cfg = EquipmentConfig::from_typed(
            "Gas Boiler".to_string(),
            "Gas Boiler".to_string(),
            GasBoilerConfig {
                zone_id: Some(1),
                loop_id: None,
                afue: 0.85,
                capacity_w: 10_000.0,
                ..GasBoilerConfig::default()
            },
        )
        .expect("the config builds");
        let mut gas = GasBoiler::new(gas_cfg.clone());
        let gas_err = gas
            .init(&gas_cfg, &env)
            .expect_err("a boiler with no loop id fails init");
        assert!(
            gas_err.to_string().contains("Gas Boiler"),
            "the error names the boiler: {gas_err}"
        );
    }

    /// Before init, a boiler whose config carries no loop id declares its
    /// fluid port with no loop: no placeholder loop stands in for the
    /// missing id, so nothing can plan or step against a loop the input
    /// never named.
    #[test]
    fn boiler_without_loop_id_declares_no_placeholder_loop() {
        let electric = ElectricBoiler::new(
            EquipmentConfig::from_typed(
                "Electric Boiler".to_string(),
                "Electric Boiler".to_string(),
                ElectricBoilerConfig {
                    zone_id: Some(1),
                    loop_id: None,
                    ..ElectricBoilerConfig::default()
                },
            )
            .expect("the config builds"),
        );
        let gas = GasBoiler::new(
            EquipmentConfig::from_typed(
                "Gas Boiler".to_string(),
                "Gas Boiler".to_string(),
                GasBoilerConfig {
                    zone_id: Some(1),
                    loop_id: None,
                    ..GasBoilerConfig::default()
                },
            )
            .expect("the config builds"),
        );
        for (name, ports) in [("electric", electric.ports()), ("gas", gas.ports())] {
            let fluid: Vec<_> = ports
                .iter()
                .filter(|port| port.port_type == hares_types::PortType::Fluid)
                .collect();
            assert_eq!(fluid.len(), 1, "the {name} boiler declares one fluid port");
            assert_eq!(
                fluid[0].loop_id, None,
                "the {name} boiler's fluid port has no loop before init binds one"
            );
        }
    }

    /// A boiler stepped with no loop bound is an error naming it, never a
    /// step on a stand-in loop.
    #[test]
    fn boiler_stepped_with_no_loop_bound_is_an_error() {
        let env = env(18.0);
        let mut electric = ElectricBoiler::new(
            EquipmentConfig::from_typed(
                "EB".to_string(),
                "Electric Boiler".to_string(),
                ElectricBoilerConfig {
                    zone_id: Some(1),
                    loop_id: None,
                    ..ElectricBoilerConfig::default()
                },
            )
            .expect("the config builds"),
        );
        let mut gas = GasBoiler::new(
            EquipmentConfig::from_typed(
                "GB".to_string(),
                "Gas Boiler".to_string(),
                GasBoilerConfig {
                    zone_id: Some(1),
                    loop_id: None,
                    ..GasBoilerConfig::default()
                },
            )
            .expect("the config builds"),
        );
        let errors = [
            electric
                .step(&env, Duration::from_secs(60), &mut PortSlots::default())
                .expect_err("an electric boiler with no loop cannot step"),
            gas.step(&env, Duration::from_secs(60), &mut PortSlots::default())
                .expect_err("a gas boiler with no loop cannot step"),
        ];
        for (err, name) in errors.iter().zip(["EB", "GB"]) {
            let msg = err.to_string();
            assert!(
                msg.contains(name) && msg.contains("no fluid loop"),
                "the error names the boiler and the missing loop, got: {msg}"
            );
        }
    }

    #[test]
    fn electric_boiler_writes_electrical_and_fluid_ports() {
        const THERMAL_OUTPUT_W: f64 = 8_000.0;
        const EIR: f64 = 1.05;

        let cfg = eb_config(THERMAL_OUTPUT_W, EIR);
        let mut eq = ElectricBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let expected_electric_w = THERMAL_OUTPUT_W * EIR;
        assert!(
            (ports.electrical.net_active_w() - expected_electric_w).abs() < 1.0,
            "electric boiler electric input must equal thermal_output * EIR"
        );
        assert!(ports.fluid[0].total_flow_kg_s > 0.0);
        assert!(
            (eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() - THERMAL_OUTPUT_W).abs() < 1e-9
        );
    }

    /// Grid outage (de-energized bus): boilers cannot run — elements/burner
    /// controls and the circulation pump are electric, so no heat enters the
    /// hydronic loop and (for gas) no fuel is burned. Islanded homes keep an
    /// energized bus and keep heating; control resumes on restoration.
    #[test]
    fn grid_outage_forces_boilers_off_and_islanded_home_keeps_heating() {
        // Electric boiler.
        let cfg = eb_config(8_000.0, 1.0);
        let mut eb = ElectricBoiler::new(cfg.clone());
        let env_nominal = env(18.0);
        eb.init(&cfg, &env_nominal).unwrap();

        let mut env_outage = env(18.0);
        env_outage.grid.voltage_pu = 0.0;
        assert_eq!(eb.update_control(&env_outage), OperatingMode::Off);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eb.step(&env_outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.fluid[0].total_flow_kg_s, 0.0);

        // Islanded: bus energized by a backup source → heating proceeds.
        let mut env_islanded = env(18.0);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        env_islanded.current_time += ChronoDuration::minutes(1);
        assert_eq!(eb.update_control(&env_islanded), OperatingMode::Heating);
        ports.zero();
        eb.step(&env_islanded, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(ports.electrical.net_active_w() > 0.0);
        assert!(ports.fluid[0].total_flow_kg_s > 0.0);

        // Gas boiler: burner controls + circulator are electric → also off,
        // no fuel burned.
        let gcfg = gb_config(10_000.0, 0.8);
        let mut gb = GasBoiler::new(gcfg.clone());
        gb.init(&gcfg, &env_nominal).unwrap();
        assert_eq!(gb.update_control(&env_outage), OperatingMode::Off);
        ports.zero();
        gb.step(&env_outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(ports.fuel.get(hares_types::FuelType::Gas), 0.0);
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.fluid[0].total_flow_kg_s, 0.0);

        // Restoration: gas boiler resumes.
        let mut env_restored = env(18.0);
        env_restored.current_time += ChronoDuration::minutes(2);
        assert_eq!(gb.update_control(&env_restored), OperatingMode::Heating);
        ports.zero();
        gb.step(&env_restored, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(ports.fuel.get(hares_types::FuelType::Gas) > 0.0);
    }

    #[test]
    fn raw_config_rejected_for_electric_boiler_with_typed_diagnostic() {
        let cfg = EquipmentConfig::raw(
            "EB".to_string(),
            "Electric Boiler".to_string(),
            std::collections::HashMap::new(),
        );
        let mut eq = ElectricBoiler::new(cfg.clone());
        let result = eq.init(&cfg, &env(18.0));
        let err = result.expect_err("raw electric boiler config must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("Electric Boiler requires typed config"));
        assert!(msg.contains("from_typed"));
    }

    #[test]
    fn raw_config_rejected_for_gas_boiler_with_typed_diagnostic() {
        let cfg = EquipmentConfig::raw(
            "GB".to_string(),
            "Gas Boiler".to_string(),
            std::collections::HashMap::new(),
        );
        let mut eq = GasBoiler::new(cfg.clone());
        let result = eq.init(&cfg, &env(18.0));
        let err = result.expect_err("raw gas boiler config must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("Gas Boiler requires typed config"));
        assert!(msg.contains("from_typed"));
    }

    #[test]
    fn gas_boiler_condensing_curve_matches_expected_at_plr_half() {
        // AFUE > 0.9 → condensing path is selected by init().
        let cfg = gb_config(10_000.0, 0.95);
        let mut eq = GasBoiler::new(cfg.clone());
        let mut env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        // Override eir_max so the expected formula uses the same value.
        eq.eir_max = 1.2;
        eq.condensing_eir_coeffs = DEFAULT_CONDENSING_EIR_COEFFS;

        eq.hvac.runtime.duty_cycle = 0.5;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        env.domains.fluid.set_from(&DomainUpdate {
            domain_id: FLUID,
            zone_temperatures_c: vec![],
            custom_payload: FluidDomainPayload::encode(&[FluidLoopState {
                loop_id: LoopId(1),
                fluid_type: FluidType::Water,
                heating_power_w: 0.0,
                cooling_power_w: 0.0,
                net_power_w: 0.0,
                mean_supply_temp_c: 45.0,
                mean_return_temp_c: 40.0,
            }]),
            interzone_exchanges: Vec::new(),
        });

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // Condensing EIR uses zone air temperature (18°C from env), not return
        // water temperature. Reference: OCHRE HVAC.py:651 t_in = self.zone.temperature.
        let plr = 0.5;
        let t_in = 18.0; // zone air temp from env()
        let c = DEFAULT_CONDENSING_EIR_COEFFS;
        let eff_curve = c[0]
            + c[1] * plr
            + c[2] * plr * plr
            + c[3] * t_in
            + c[4] * t_in * t_in
            + c[5] * plr * t_in;
        let expected_eir = 1.2 / eff_curve;
        let observed_eir = eq.telemetry().get(tk::EIR).unwrap();
        assert!(
            (observed_eir - expected_eir).abs() < 1e-3,
            "condensing EIR at PLR=0.5, t_zone=18°C: observed={observed_eir}, expected={expected_eir}"
        );
    }

    /// A fluid payload that does not decode fails the step naming the boiler
    /// and the loop: corrupt fluid state is not the absence of fluid state
    /// (whose first step runs on the configured return temperature).
    #[test]
    fn a_fluid_payload_that_does_not_decode_fails_the_step() {
        let cfg = gb_config(10_000.0, 0.95);
        let mut eq = GasBoiler::new(cfg.clone());
        let mut env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.hvac.runtime.duty_cycle = 0.5;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        env.domains.fluid.set_from(&DomainUpdate {
            domain_id: FLUID,
            zone_temperatures_c: vec![],
            // A length that is not a multiple of the 7-wide state row: the
            // decode cannot read it.
            custom_payload: Some(vec![1.0, 0.0, 2.0]),
            interzone_exchanges: Vec::new(),
        });

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        let err = eq
            .step(&env, Duration::from_secs(60), &mut ports)
            .expect_err("a corrupt fluid payload must fail the step");
        let shown = err.to_string();
        assert!(
            shown.contains("Gas Boiler") && shown.contains("does not decode"),
            "the error names the boiler and the unreadable payload: {shown}"
        );

        // A decoded payload that does not carry the bound loop fails the
        // same way: a bound loop the fluid domain does not carry is a wiring
        // defect, not a step on the configured return temperature.
        env.domains.fluid.set_from(&DomainUpdate {
            domain_id: FLUID,
            zone_temperatures_c: vec![],
            custom_payload: FluidDomainPayload::encode(&[FluidLoopState {
                loop_id: LoopId(2),
                fluid_type: FluidType::Water,
                heating_power_w: 0.0,
                cooling_power_w: 0.0,
                net_power_w: 0.0,
                mean_supply_temp_c: 45.0,
                mean_return_temp_c: 40.0,
            }]),
            interzone_exchanges: Vec::new(),
        });
        let err = eq
            .step(&env, Duration::from_secs(60), &mut ports)
            .expect_err("a missing loop state must fail the step");
        let shown = err.to_string();
        assert!(
            shown.contains("LoopId(1)") && shown.contains("no loop"),
            "the error names the missing loop: {shown}"
        );
    }

    /// The first step's absent payload stays silent: before the fluid
    /// domain's first publish the boiler's configured return temperature
    /// covers the step, with no warning and no health event.
    #[test]
    fn the_first_step_absent_payload_runs_on_the_configured_return_temperature() {
        let cfg = gb_config(10_000.0, 0.95);
        let mut eq = GasBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.hvac.runtime.duty_cycle = 0.5;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        // No fluid payload at all: the slot was never written.
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the first step's absent payload runs on the configured return temp");
        let configured = eq.telemetry().get(tk::RETURN_TEMP_C).unwrap();
        assert_eq!(
            configured, DEFAULT_RETURN_TEMP_C,
            "the absent payload's return temperature is the configured one"
        );

        let mut warnings = Vec::new();
        eq.drain_warnings(&mut warnings);
        assert!(
            warnings.is_empty(),
            "the first step's absence stays silent: {warnings:?}"
        );
        let counts = Equipment::take_health_counts(&mut eq);
        assert_eq!(
            counts.fluid_payload_absences, 0,
            "the first step's absence is not a health event"
        );
    }

    /// A fluid payload that goes absent after the fluid domain has
    /// published once is the established degradation: the step still runs
    /// on the configured return temperature, and the absence is a logged
    /// warning counted in the run's health. An unbounded silent escape
    /// would substitute the configured temperature for any step's missing
    /// payload without a trace.
    #[test]
    fn an_absent_payload_after_the_first_publish_warns_and_counts() {
        let cfg = gb_config(10_000.0, 0.95);
        let mut eq = GasBoiler::new(cfg.clone());
        let mut env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.hvac.runtime.duty_cycle = 0.5;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        let payload = DomainUpdate {
            domain_id: FLUID,
            zone_temperatures_c: vec![],
            custom_payload: FluidDomainPayload::encode(&[FluidLoopState {
                loop_id: LoopId(1),
                fluid_type: FluidType::Water,
                heating_power_w: 0.0,
                cooling_power_w: 0.0,
                net_power_w: 0.0,
                mean_supply_temp_c: 45.0,
                mean_return_temp_c: 40.0,
            }]),
            interzone_exchanges: Vec::new(),
        };

        // Step 1: the fluid domain publishes; the return temperature is the
        // payload's.
        env.domains.fluid.set_from(&payload);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the published payload decodes");
        assert_eq!(eq.telemetry().get(tk::RETURN_TEMP_C).unwrap(), 40.0);

        // Step 2: the payload goes absent after the publish. The step still
        // runs on the configured return temperature, and the absence is
        // counted.
        env.domains.fluid.clear();
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the absent payload degrades to the configured return temp");
        assert_eq!(
            eq.telemetry().get(tk::RETURN_TEMP_C).unwrap(),
            DEFAULT_RETURN_TEMP_C,
            "the configured return temperature covers the absent payload"
        );

        let mut warnings = Vec::new();
        eq.drain_warnings(&mut warnings);
        assert_eq!(warnings.len(), 1, "the late absence warns: {warnings:?}");
        assert!(
            warnings[0].message.contains("Gas Boiler 'GB'")
                && warnings[0].message.contains("LoopId(1)"),
            "the warning names the boiler and the loop: {:?}",
            warnings[0].message
        );
        let counts = Equipment::take_health_counts(&mut eq);
        assert_eq!(
            counts.fluid_payload_absences, 1,
            "the late absence is counted in the run's health"
        );

        // The count is take-semantics: a clean step reports none.
        let counts = Equipment::take_health_counts(&mut eq);
        assert_eq!(counts.fluid_payload_absences, 0);
    }

    /// A run whose payload stays absent warns once and counts every
    /// absent step: the first absence carries the detail, the rest are
    /// counted silently in the run's health, so a payload starved for a
    /// year of steps cannot flood the run's warning log with a line per
    /// step.
    #[test]
    fn repeated_absent_payloads_warn_once_and_count_every_step() {
        let cfg = gb_config(10_000.0, 0.95);
        let mut eq = GasBoiler::new(cfg.clone());
        let mut env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.hvac.runtime.duty_cycle = 0.5;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        let payload = DomainUpdate {
            domain_id: FLUID,
            zone_temperatures_c: vec![],
            custom_payload: FluidDomainPayload::encode(&[FluidLoopState {
                loop_id: LoopId(1),
                fluid_type: FluidType::Water,
                heating_power_w: 0.0,
                cooling_power_w: 0.0,
                net_power_w: 0.0,
                mean_supply_temp_c: 45.0,
                mean_return_temp_c: 40.0,
            }]),
            interzone_exchanges: Vec::new(),
        };

        // The fluid domain publishes once; the marker flips true.
        env.domains.fluid.set_from(&payload);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the published payload decodes");

        // Ten absent-payload steps: every one counted, exactly one warned.
        env.domains.fluid.clear();
        for _ in 0..10 {
            eq.step(&env, Duration::from_secs(60), &mut ports)
                .expect("the absent payload degrades to the configured return temp");
        }
        let counts = Equipment::take_health_counts(&mut eq);
        assert_eq!(
            counts.fluid_payload_absences, 10,
            "every absent-payload step is counted in the run's health"
        );
        let mut warnings = Vec::new();
        eq.drain_warnings(&mut warnings);
        assert_eq!(
            warnings.len(),
            1,
            "the absent payload warns once per run, not once per step: {warnings:?}"
        );
        assert!(
            warnings[0]
                .message
                .contains("counted silently in the run health's fluid_payload_absences"),
            "the warning names where the silent counts surface: {:?}",
            warnings[0].message
        );
    }

    #[test]
    fn condensing_is_more_efficient_than_non_condensing_at_partial_load() {
        // AFUE 0.95 → condensing; AFUE 0.8 → non-condensing.
        let cond_cfg = gb_config(10_000.0, 0.95);
        let non_cfg = gb_config(10_000.0, 0.80);

        let mut cond_boiler = GasBoiler::new(cond_cfg.clone());
        let mut non_boiler = GasBoiler::new(non_cfg.clone());
        let env = env(18.0);
        cond_boiler.init(&cond_cfg, &env).unwrap();
        non_boiler.init(&non_cfg, &env).unwrap();
        // Force non-condensing path explicitly so the test intent is clear.
        non_boiler.condensing = false;
        non_boiler.non_condensing_eir_coeffs = DEFAULT_NON_CONDENSING_EIR_COEFFS;

        cond_boiler.hvac.runtime.duty_cycle = 0.5;
        cond_boiler.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;
        non_boiler.hvac.runtime.duty_cycle = 0.5;
        non_boiler.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };

        cond_boiler
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        ports.zero();
        non_boiler
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();

        let cond_eff = 1.0 / cond_boiler.telemetry().get(tk::EIR).unwrap();
        let non_eff = 1.0 / non_boiler.telemetry().get(tk::EIR).unwrap();
        assert!(cond_eff > non_eff);
    }

    /// Checkpoint restore contract (both boiler variants): a restored core
    /// output must satisfy the workspace's own `validate_core_contract`
    /// (presence rules and the mode/flow guard). Pre-fix, the restore
    /// published `CoreOutput::default()` — all fields `None` against the
    /// declared capabilities (electric: ELECTRIC/REACTIVE/HAS_MODE/THERMAL/
    /// HAS_SETPOINT; gas: plus FUEL).
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        // Electric boiler face.
        {
            let cfg = eb_config(10_000.0, 0.80);
            let mut eq = ElectricBoiler::new(cfg.clone());
            let env = env(18.0);
            eq.init(&cfg, &env).unwrap();
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                fluid: vec![hares_types::FluidAccumulator::new(
                    LoopId(1),
                    FluidType::Water,
                )],
                ..PortSlots::default()
            };
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let state = eq.save_state().unwrap();

            let mut restored = ElectricBoiler::new(cfg);
            restored.init(&eb_config(10_000.0, 0.80), &env).unwrap();
            restored.load_state(&state).unwrap();
            hares_types::validate_core_contract(
                restored.descriptor(),
                restored.core_output(),
                &mut Vec::new(),
            )
            .expect("an electric boiler checkpoint must restore a contract-valid output");
        }
        // Gas boiler face (the fuel arm).
        {
            let cfg = gb_config(10_000.0, 0.80);
            let mut eq = GasBoiler::new(cfg.clone());
            let env = env(18.0);
            eq.init(&cfg, &env).unwrap();
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                fluid: vec![hares_types::FluidAccumulator::new(
                    LoopId(1),
                    FluidType::Water,
                )],
                ..PortSlots::default()
            };
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let state = eq.save_state().unwrap();

            let mut restored = GasBoiler::new(cfg);
            restored.init(&gb_config(10_000.0, 0.80), &env).unwrap();
            restored.load_state(&state).unwrap();
            hares_types::validate_core_contract(
                restored.descriptor(),
                restored.core_output(),
                &mut Vec::new(),
            )
            .expect("a gas boiler checkpoint must restore a contract-valid output");
        }
    }

    #[test]
    fn checkpoint_restore_preserves_min_on_hold() {
        let mut electric = ElectricBoilerConfig {
            zone_id: Some(1),
            loop_id: Some(1),
            eir: 0.8,
            capacity_w: 10_000.0,
            ..ElectricBoilerConfig::default()
        };
        electric.setpoint.min_on_time_s = Some(180.0);
        let electric =
            EquipmentConfig::from_typed("EB".to_string(), "Electric Boiler".to_string(), electric)
                .unwrap();
        let mut gas = GasBoilerConfig {
            zone_id: Some(1),
            loop_id: Some(1),
            afue: 0.8,
            capacity_w: 10_000.0,
            ..GasBoilerConfig::default()
        };
        gas.setpoint.min_on_time_s = Some(180.0);
        let gas =
            EquipmentConfig::from_typed("GB".to_string(), "Gas Boiler".to_string(), gas).unwrap();

        let registry = EquipmentRegistry::new();
        for (kind, cfg) in [("Electric Boiler", electric), ("Gas Boiler", gas)] {
            let initial = env(18.0);
            let mut continuous = registry.create(kind, cfg.clone()).unwrap();
            continuous.init(&cfg, &initial).unwrap();
            assert_eq!(continuous.update_control(&initial), OperatingMode::Heating);
            let checkpoint = continuous.save_state().unwrap();

            let mut held = env(30.0);
            held.current_time += ChronoDuration::seconds(60);
            assert_eq!(continuous.update_control(&held), OperatingMode::Heating);
            let mut restored = registry.create(kind, cfg.clone()).unwrap();
            restored.init(&cfg, &held).unwrap();
            restored.load_state(&checkpoint).unwrap();
            assert_eq!(
                restored.update_control(&held),
                OperatingMode::Heating,
                "{kind}: restore must preserve the initial on-mode timestamp"
            );

            let mut released = held;
            released.current_time += ChronoDuration::seconds(120);
            assert_eq!(continuous.update_control(&released), OperatingMode::Off);
            assert_eq!(restored.update_control(&released), OperatingMode::Off);
        }
    }

    /// A checkpoint taken mid-cycle restores the live `mode_start_at` and
    /// resumes the same mode-timing and delivered-energy trajectory as an
    /// uninterrupted run for both boiler variants, holding the minimum on-time
    /// through the restored step and releasing both runs on the same future
    /// transition.
    #[test]
    fn checkpoint_restore_preserves_mode_start_and_matches_continuous_trajectory() {
        macro_rules! check_boiler_trajectory {
            ($ty:ty, $class:literal, $cfg:expr) => {{
                let cfg = $cfg;
                let initial = env(18.0);
                let t0 = initial.current_time;
                let step_secs = 60;

                let mut continuous = <$ty>::new(cfg.clone());
                continuous.init(&cfg, &initial).unwrap();
                assert_eq!(continuous.update_control(&initial), OperatingMode::Heating);
                let mut ports = PortSlots::from_declarations(continuous.ports());
                continuous
                    .step(&initial, Duration::from_secs(step_secs), &mut ports)
                    .unwrap();
                assert_eq!(
                    continuous.hvac.thermostat_fsm.mode_start_at,
                    Some(t0),
                    "{}: precondition: the heating run starts at the initial instant",
                    $class
                );
                let checkpoint = continuous.save_state().unwrap();

                let mut restore_seed = env(18.0);
                restore_seed.current_time = t0 + ChronoDuration::seconds(60);
                let mut restored = <$ty>::new(cfg.clone());
                restored.init(&cfg, &restore_seed).unwrap();
                assert_eq!(
                    restored.hvac.thermostat_fsm.mode_start_at,
                    Some(restore_seed.current_time),
                    "{}: precondition: init starts its own mode clock at the restore instant",
                    $class
                );
                restored.load_state(&checkpoint).unwrap();
                assert_eq!(
                    restored.hvac.thermostat_fsm.mode_start_at,
                    continuous.hvac.thermostat_fsm.mode_start_at,
                    "{}: restore must preserve the live mode_start_at value",
                    $class
                );
                assert_eq!(
                    restored.hvac.thermostat_fsm.last_mode_switch_at,
                    continuous.hvac.thermostat_fsm.last_mode_switch_at,
                    "{}: restore preserves last_mode_switch_at",
                    $class
                );
                assert_eq!(
                    restored.hvac.thermostat_fsm.mode,
                    continuous.hvac.thermostat_fsm.mode,
                    "{}: restore preserves the thermostat mode",
                    $class
                );

                let mut cumulative_continuous_j = 0.0;
                let mut cumulative_restored_j = 0.0;
                let trajectory = [
                    (60, 30.0, OperatingMode::Heating, ThermostatMode::Heating, 0, true),
                    (120, 30.0, OperatingMode::Heating, ThermostatMode::Heating, 0, true),
                    (180, 30.0, OperatingMode::Off, ThermostatMode::Deadband, 180, false),
                    (240, 15.0, OperatingMode::Off, ThermostatMode::Deadband, 180, false),
                    (360, 15.0, OperatingMode::Heating, ThermostatMode::Heating, 360, true),
                ];
                for (
                    offset_s,
                    zone_temp_c,
                    expected_operating,
                    expected_mode,
                    expected_start_s,
                    expected_delivery,
                ) in trajectory
                {
                    let mut step_env = env(zone_temp_c);
                    step_env.current_time = t0 + ChronoDuration::seconds(offset_s);
                    let continuous_operating = continuous.update_control(&step_env);
                    let restored_operating = restored.update_control(&step_env);
                    assert_eq!(
                        restored_operating, continuous_operating,
                        "{} offset {offset_s}s: restored and continuous operating modes agree",
                        $class
                    );
                    assert_eq!(
                        continuous_operating, expected_operating,
                        "{} offset {offset_s}s: continuous operating mode",
                        $class
                    );
                    for (label, eq) in [("continuous", &continuous), ("restored", &restored)] {
                        assert_eq!(
                            eq.hvac.thermostat_fsm.mode, expected_mode,
                            "{} {label} offset {offset_s}s: thermostat mode",
                            $class
                        );
                        assert_eq!(
                            eq.hvac.thermostat_fsm.mode_start_at,
                            Some(t0 + ChronoDuration::seconds(expected_start_s)),
                            "{} {label} offset {offset_s}s: mode_start_at",
                            $class
                        );
                    }
                    assert_eq!(
                        restored.hvac.thermostat_fsm.mode_start_at,
                        continuous.hvac.thermostat_fsm.mode_start_at,
                        "{} offset {offset_s}s: restored and continuous mode_start_at agree",
                        $class
                    );
                    let mut continuous_ports = PortSlots::from_declarations(continuous.ports());
                    let mut restored_ports = PortSlots::from_declarations(restored.ports());
                    continuous
                        .step(
                            &step_env,
                            Duration::from_secs(step_secs),
                            &mut continuous_ports,
                        )
                        .unwrap();
                    restored
                        .step(
                            &step_env,
                            Duration::from_secs(step_secs),
                            &mut restored_ports,
                        )
                        .unwrap();
                    let continuous_delivery = continuous
                        .telemetry()
                        .get(tk::THERMAL_OUTPUT_W)
                        .unwrap_or(0.0);
                    let restored_delivery = restored
                        .telemetry()
                        .get(tk::THERMAL_OUTPUT_W)
                        .unwrap_or(0.0);
                    assert_eq!(
                        restored_delivery.to_bits(),
                        continuous_delivery.to_bits(),
                        "{} offset {offset_s}s: restored and continuous delivered heat agree on bits",
                        $class
                    );
                    for key in [tk::ELECTRIC_KW, tk::FUEL_INPUT_W] {
                        assert_eq!(
                            restored.telemetry().get(key).map(f64::to_bits),
                            continuous.telemetry().get(key).map(f64::to_bits),
                            "{} offset {offset_s}s: restored and continuous {key} agree on bits",
                            $class
                        );
                    }
                    assert_eq!(
                        continuous_delivery > 0.0, expected_delivery,
                        "{} offset {offset_s}s: expected delivery state",
                        $class
                    );
                    cumulative_continuous_j += continuous_delivery * step_secs as f64;
                    cumulative_restored_j += restored_delivery * step_secs as f64;
                }
                assert_eq!(
                    cumulative_restored_j.to_bits(),
                    cumulative_continuous_j.to_bits(),
                    "{}: the restored run delivers the same cumulative energy as the continuous run",
                    $class
                );
                assert!(cumulative_continuous_j > 0.0);
            }};
        }

        let mut electric = ElectricBoilerConfig {
            zone_id: Some(1),
            loop_id: Some(1),
            eir: 0.8,
            capacity_w: 10_000.0,
            ..ElectricBoilerConfig::default()
        };
        electric.setpoint.min_on_time_s = Some(180.0);
        electric.setpoint.min_off_time_s = Some(120.0);
        let electric =
            EquipmentConfig::from_typed("EB".to_string(), "Electric Boiler".to_string(), electric)
                .unwrap();
        let mut gas = GasBoilerConfig {
            zone_id: Some(1),
            loop_id: Some(1),
            afue: 0.8,
            capacity_w: 10_000.0,
            ..GasBoilerConfig::default()
        };
        gas.setpoint.min_on_time_s = Some(180.0);
        gas.setpoint.min_off_time_s = Some(120.0);
        let gas =
            EquipmentConfig::from_typed("GB".to_string(), "Gas Boiler".to_string(), gas).unwrap();

        check_boiler_trajectory!(ElectricBoiler, "Electric Boiler", electric);
        check_boiler_trajectory!(GasBoiler, "Gas Boiler", gas);
    }

    #[test]
    fn gas_boiler_state_round_trip_preserves_outputs() {
        let cfg = gb_config(10_000.0, 0.80);
        let mut eq = GasBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = GasBoiler::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.telemetry().get(tk::FUEL_INPUT_W),
            eq.telemetry().get(tk::FUEL_INPUT_W)
        );
    }

    /// Non-condensing EIR at PLR=0.5, outlet_temp=82.22°C against OCHRE-derived
    /// reference. The 10-coefficient polynomial uses outlet water temperature.
    #[test]
    fn non_condensing_eir_at_plr_half_matches_ochre_reference() {
        // AFUE 0.8 → non-condensing path.
        let cfg = gb_config(10_000.0, 0.80);
        let mut eq = GasBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        eq.hvac.runtime.duty_cycle = 0.5;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // Compute expected EIR from the 10-coeff polynomial at PLR=0.5, t_out=82.22°C
        let plr = 0.5;
        let t_out = 82.22; // default non-condensing outlet temp
        let c = DEFAULT_NON_CONDENSING_EIR_COEFFS;
        let curve = c[0]
            + c[1] * plr
            + c[2] * plr * plr
            + c[3] * t_out
            + c[4] * t_out * t_out
            + c[5] * plr * t_out
            + c[6] * plr * plr * plr
            + c[7] * t_out * t_out * t_out
            + c[8] * plr * plr * t_out
            + c[9] * plr * t_out * t_out;
        let eir_max = 1.0 / 0.8;
        let expected_eir = eir_max / curve;
        let observed_eir = eq.telemetry().get(tk::EIR).unwrap();
        assert!(
            (observed_eir - expected_eir).abs() < 1e-3,
            "non-condensing EIR at PLR=0.5, t_out=82.22°C: observed={observed_eir}, expected={expected_eir}"
        );

        // Verify EIR varies from eir_max (not constant efficiency)
        assert!(
            (observed_eir - eir_max).abs() > 1e-6,
            "non-condensing EIR should vary with PLR, not be constant"
        );
    }

    #[test]
    fn gas_boiler_jacket_loss_writes_to_thermal_port_and_conserves_energy() {
        // Non-condensing boiler at 80% AFUE: the combustion residual
        // (fuel_input - thermal_output) splits by the flue/jacket shares; the
        // zone's JacketLoss is the jacket share only (the flue share leaves
        // outdoors).
        let cfg = gb_config(10_000.0, 0.80);
        let mut eq = GasBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        // Force full-load operation.
        eq.hvac.runtime.duty_cycle = 1.0;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let fuel_input_w = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let thermal_output_w = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let jacket_loss_w = eq.telemetry().get(tk::JACKET_LOSS_W).unwrap();

        // Fuel > thermal output for a sub-unity efficiency boiler.
        assert!(
            fuel_input_w > thermal_output_w,
            "fuel_input_w={fuel_input_w} should exceed thermal_output_w={thermal_output_w}"
        );

        // Energy conservation: the jacket gets its share of the combustion
        // residual (default flue 0.9 -> jacket 0.1; no pump here).
        let loss_w = fuel_input_w - thermal_output_w;
        let expected_jacket = (1.0 - DEFAULT_GAS_BOILER_FLUE_LOSS_FRACTION) * loss_w;
        assert!(
            (jacket_loss_w - expected_jacket).abs() < 1e-6,
            "jacket_loss_w={jacket_loss_w} != the jacket share of the residual {expected_jacket}"
        );

        // Jacket loss appears in the zone thermal port under JacketLoss category.
        use hares_types::ThermalCategory;
        let zone_jacket = ports.thermal[0].sensible_for_category(ThermalCategory::JacketLoss);
        assert!(
            (zone_jacket - jacket_loss_w).abs() < 1e-6,
            "thermal port jacket loss={zone_jacket} != telemetry jacket_loss_w={jacket_loss_w}"
        );

        // Total sensible gain equals thermal output + jacket share: the flue
        // share does not reach the zone.
        let total_sensible = ports.thermal[0].sensible_gain_w;
        let expected_total = thermal_output_w + jacket_loss_w;
        assert!(
            (total_sensible - expected_total).abs() < 1e-6,
            "total sensible={:.4} != thermal_output + jacket_loss = {:.4} + {:.4} = {:.4}",
            total_sensible,
            thermal_output_w,
            jacket_loss_w,
            expected_total
        );
    }

    #[test]
    fn partial_bus_availability_scales_gas_boiler_fuel_heat_and_losses() {
        let cfg = gb_config_with_fraction(10_000.0, 0.80, Some(1.0), Some(80.0));
        let run = |state: &EnvironmentState| {
            let mut eq = GasBoiler::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            eq.update_control(state);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                fluid: vec![hares_types::FluidAccumulator::new(
                    LoopId(1),
                    FluidType::Water,
                )],
                ..PortSlots::default()
            };
            eq.step(state, Duration::from_secs(60), &mut ports).unwrap();
            (eq, ports)
        };

        let full = run(&env(18.0));
        let mut transfer_env = env(18.0);
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        for key in [
            tk::THERMAL_OUTPUT_W,
            tk::FUEL_INPUT_W,
            tk::ELECTRIC_KW,
            tk::JACKET_LOSS_W,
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
            (partial.1.fuel.get(hares_types::FuelType::Gas)
                - full.1.fuel.get(hares_types::FuelType::Gas) * 0.5)
                .abs()
                < 1e-9
        );
        assert!(
            (partial.1.thermal[0].sensible_gain_w - full.1.thermal[0].sensible_gain_w * 0.5).abs()
                < 1e-9
        );
        assert!(
            (partial.1.fluid[0].total_thermal_power_w
                - full.1.fluid[0].total_thermal_power_w * 0.5)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn gas_boiler_no_jacket_loss_when_off() {
        let cfg = gb_config(10_000.0, 0.80);
        let mut eq = GasBoiler::new(cfg.clone());
        let env = env(22.0); // above setpoint -- boiler should be off
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        use hares_types::ThermalCategory;
        assert_eq!(
            ports.thermal[0].sensible_for_category(ThermalCategory::JacketLoss),
            0.0,
            "jacket loss must be zero when boiler is off"
        );
        assert_eq!(
            eq.telemetry().get(tk::JACKET_LOSS_W).unwrap(),
            0.0,
            "telemetry jacket_loss_w must be zero when boiler is off"
        );
    }

    #[test]
    fn registry_includes_boiler_aliases_and_thermal_stage() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Electric Boiler").is_some());
        assert!(registry.get("Gas Boiler").is_some());

        let eq = registry
            .create("Gas Boiler", gb_config(10_000.0, 0.80))
            .unwrap();
        assert_eq!(eq.descriptor().stage, ExecutionStage::Thermal);
    }

    /// Run one minute-long step of an electric boiler configured with the
    /// given load fraction and circulation-pump power.
    fn run_electric_boiler_step(
        fraction_load_served: Option<f64>,
        pump_power_w: f64,
    ) -> (ElectricBoiler, PortSlots) {
        let cfg = eb_config_with_fraction(8_000.0, 1.0, fraction_load_served, Some(pump_power_w));
        let env = env(18.0);
        let mut eq = ElectricBoiler::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (eq, ports)
    }

    /// Run one minute-long step of a gas boiler configured with the given load
    /// fraction and circulation-pump power.
    fn run_gas_boiler_step(
        fraction_load_served: Option<f64>,
        pump_power_w: f64,
    ) -> (GasBoiler, PortSlots) {
        let cfg = gb_config_with_fraction(10_000.0, 0.80, fraction_load_served, Some(pump_power_w));
        let env = env(18.0);
        let mut eq = GasBoiler::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (eq, ports)
    }

    /// The declared load fraction no longer scales an electric boiler's
    /// delivered heat, element draw, or pump draw: a positive fraction
    /// delivers the same output as the full-fraction reference, and a zero
    /// fraction delivers and meters nothing.
    #[test]
    fn electric_boiler_load_fraction_does_not_scale_thermal_or_electrical_output() {
        let (full, full_ports) = run_electric_boiler_step(Some(1.0), 80.0);
        let (half, half_ports) = run_electric_boiler_step(Some(0.5), 80.0);
        let (zero, zero_ports) = run_electric_boiler_step(Some(0.0), 80.0);

        for (label, key) in [
            ("thermal", tk::THERMAL_OUTPUT_W),
            ("electric", tk::ELECTRIC_KW),
            ("pump", tk::PUMP_POWER_KW),
        ] {
            let base = full.telemetry().get(key).unwrap();
            assert!(base > 0.0, "the full-fraction {label} output is positive");
            let partial = half.telemetry().get(key).unwrap();
            assert!(
                (partial - base).abs() < 1e-6,
                "load fraction 0.5 must not scale {label} output: {base} -> {partial}"
            );
            assert_eq!(
                zero.telemetry().get(key).unwrap(),
                0.0,
                "load fraction 0.0 produces no {label} output"
            );
        }

        assert!(
            (half_ports.electrical.net_active_w() - full_ports.electrical.net_active_w()).abs()
                < 1e-6,
            "load fraction 0.5 must not scale the electrical port"
        );
        assert!(
            (half_ports.thermal[0].sensible_gain_w - full_ports.thermal[0].sensible_gain_w).abs()
                < 1e-6,
            "load fraction 0.5 must not scale the thermal port"
        );
        assert_eq!(zero_ports.electrical.net_active_w(), 0.0);
        assert_eq!(zero_ports.thermal[0].sensible_gain_w, 0.0);
    }

    /// The declared load fraction no longer scales a gas boiler's delivered
    /// heat, fuel input, pump draw, or jacket loss: a positive fraction
    /// delivers the same output as the full-fraction reference, and a zero
    /// fraction delivers and meters nothing.
    #[test]
    fn gas_boiler_load_fraction_does_not_scale_thermal_or_fuel_output() {
        let (full, full_ports) = run_gas_boiler_step(Some(1.0), 80.0);
        let (half, half_ports) = run_gas_boiler_step(Some(0.5), 80.0);
        let (zero, zero_ports) = run_gas_boiler_step(Some(0.0), 80.0);

        for (label, key) in [
            ("thermal", tk::THERMAL_OUTPUT_W),
            ("fuel", tk::FUEL_INPUT_W),
            ("electric", tk::ELECTRIC_KW),
            ("jacket", tk::JACKET_LOSS_W),
        ] {
            let base = full.telemetry().get(key).unwrap();
            assert!(base > 0.0, "the full-fraction {label} output is positive");
            let partial = half.telemetry().get(key).unwrap();
            assert!(
                (partial - base).abs() < 1e-6,
                "load fraction 0.5 must not scale {label} output: {base} -> {partial}"
            );
            assert_eq!(
                zero.telemetry().get(key).unwrap(),
                0.0,
                "load fraction 0.0 produces no {label} output"
            );
        }

        assert!(
            (half_ports.thermal[0].sensible_gain_w - full_ports.thermal[0].sensible_gain_w).abs()
                < 1e-6,
            "load fraction 0.5 must not scale the thermal port, including jacket loss"
        );
        assert!(
            (half_ports.fuel.get(hares_types::FuelType::Gas)
                - full_ports.fuel.get(hares_types::FuelType::Gas))
            .abs()
                < 1e-6,
            "load fraction 0.5 must not scale the fuel port"
        );
        assert!(
            (half_ports.electrical.net_active_w() - full_ports.electrical.net_active_w()).abs()
                < 1e-6,
            "load fraction 0.5 must not scale the electrical port"
        );
        assert_eq!(zero_ports.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(zero_ports.fuel.get(hares_types::FuelType::Gas), 0.0);
        assert_eq!(zero_ports.electrical.net_active_w(), 0.0);
    }

    #[test]
    fn unity_dse_ideal_capacity_preserves_boiler_output_bits() {
        for (class, cfg) in [
            ("Electric Boiler", eb_config(8_000.0, 1.0)),
            ("Gas Boiler", gb_config(8_000.0, 0.8)),
        ] {
            let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            let env = env(18.0);
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 4_000.0,
                degraded: false,
            })
            .unwrap();

            let mut ports = PortSlots {
                thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
                fluid: vec![hares_types::FluidAccumulator::new(
                    LoopId(1),
                    FluidType::Water,
                )],
                ..PortSlots::default()
            };
            eq.update_control(&env);
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

            assert_eq!(
                eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap().to_bits(),
                4_000.0f64.to_bits(),
                "{class}: unity-DSE IdealCapacity must preserve the requested output bit-identically"
            );
        }
    }

    /// An arrived zero ideal request holds both boiler classes off: the
    /// preview reports no call and the committed step delivers no heat, while
    /// a positive request keeps the preview and the committed delivery in step.
    #[test]
    fn zero_ideal_request_holds_off_boiler_preview_and_step() {
        for (class, cfg) in [
            ("Electric Boiler", eb_config(8_000.0, 1.0)),
            ("Gas Boiler", gb_config(8_000.0, 0.8)),
        ] {
            let environment = env(18.0);
            for (request_w, expected_call) in [(0.0, false), (4_000.0, true)] {
                let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &environment).unwrap();
                eq.prepare_control(&environment);
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: request_w,
                    degraded: false,
                })
                .unwrap();

                assert_eq!(
                    eq.preview_hvac_call(&environment),
                    expected_call,
                    "{class}: request {request_w} W preview"
                );
                eq.update_control(&environment);
                let mut ports = PortSlots {
                    thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                    fluid: vec![hares_types::FluidAccumulator::new(
                        LoopId(1),
                        FluidType::Water,
                    )],
                    ..PortSlots::default()
                };
                eq.step(&environment, Duration::from_secs(60), &mut ports)
                    .unwrap();
                assert_eq!(
                    eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() > 0.0,
                    expected_call,
                    "{class}: request {request_w} W stepped delivery"
                );
            }
        }
    }

    /// A forced `Heating` override re-arms full duty in the committing control
    /// pass, so the preview keeps reporting a call beside an arrived zero
    /// request and the step delivers at full rated output.
    #[test]
    fn forced_heating_override_keeps_boiler_call_beside_zero_ideal_request() {
        for (class, cfg) in [
            ("Electric Boiler", eb_config(8_000.0, 1.0)),
            ("Gas Boiler", gb_config(8_000.0, 0.8)),
        ] {
            let environment = env(18.0);
            let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            eq.init(&cfg, &environment).unwrap();
            eq.prepare_control(&environment);
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Heating,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 0.0,
                degraded: false,
            })
            .unwrap();

            assert!(
                eq.preview_hvac_call(&environment),
                "{class}: the forced heating override keeps the boiler call active"
            );
            assert_eq!(
                eq.update_control(&environment),
                OperatingMode::Heating,
                "{class}"
            );
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                fluid: vec![hares_types::FluidAccumulator::new(
                    LoopId(1),
                    FluidType::Water,
                )],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(
                eq.telemetry().get(tk::THERMAL_OUTPUT_W),
                Some(8_000.0),
                "{class}: the forced heating commit must deliver rated output"
            );
        }
    }

    #[test]
    fn test_supply_temp_glycol_vs_water() {
        const CAPACITY_W: f64 = 8_000.0;
        const FLOW_KG_S: f64 = 0.5;
        const WATER_CP: f64 = 4_180.0;
        const GLYCOL_CP: f64 = 3_800.0;

        let water_cfg = EquipmentConfig::from_typed(
            "EB-water".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                eir: 1.0,
                capacity_w: CAPACITY_W,
                flow_rate_kg_s: FLOW_KG_S,
                fluid_type: FluidType::Water,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        let glycol_cfg = EquipmentConfig::from_typed(
            "EB-glycol".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                eir: 1.0,
                capacity_w: CAPACITY_W,
                flow_rate_kg_s: FLOW_KG_S,
                fluid_type: FluidType::Glycol,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();

        let env = env(18.0);
        let mut water_eq = ElectricBoiler::new(water_cfg.clone());
        let mut glycol_eq = ElectricBoiler::new(glycol_cfg.clone());
        water_eq.init(&water_cfg, &env).unwrap();
        glycol_eq.init(&glycol_cfg, &env).unwrap();

        let mut water_ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        let mut glycol_ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Glycol,
            )],
            ..PortSlots::default()
        };

        water_eq.update_control(&env);
        water_eq
            .step(&env, Duration::from_secs(60), &mut water_ports)
            .unwrap();
        glycol_eq.update_control(&env);
        glycol_eq
            .step(&env, Duration::from_secs(60), &mut glycol_ports)
            .unwrap();

        let water_supply = water_eq.telemetry().get(tk::SUPPLY_TEMP_C).unwrap();
        let glycol_supply = glycol_eq.telemetry().get(tk::SUPPLY_TEMP_C).unwrap();
        let return_temp = water_eq.telemetry().get(tk::RETURN_TEMP_C).unwrap();

        let dt_water = water_supply - return_temp;
        let dt_glycol = glycol_supply - return_temp;

        // ΔT_glycol / ΔT_water = cp_water / cp_glycol
        let expected_ratio = WATER_CP / GLYCOL_CP;
        let actual_ratio = dt_glycol / dt_water;
        assert!(
            (actual_ratio - expected_ratio).abs() < 1e-6,
            "glycol ΔT ratio {actual_ratio} != expected {expected_ratio}: water_dt={dt_water}, glycol_dt={dt_glycol}"
        );

        // Glycol ΔT must be strictly larger (lower cp → larger temp rise)
        assert!(
            dt_glycol > dt_water,
            "glycol ΔT ({dt_glycol}) must exceed water ΔT ({dt_water})"
        );
    }

    #[test]
    fn test_fluid_type_plumbed_to_cp() {
        const CAPACITY_W: f64 = 5_000.0;
        const EIR: f64 = 1.0;
        const WATER_CP: f64 = 4_180.0;
        const GLYCOL_CP: f64 = 3_800.0;

        // Step 1: configure with Water, verify cp_used is water cp
        let water_cfg = EquipmentConfig::from_typed(
            "EB-cp-test".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                eir: EIR,
                capacity_w: CAPACITY_W,
                fluid_type: FluidType::Water,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        let env = env(18.0);
        let mut eq = ElectricBoiler::new(water_cfg.clone());
        eq.init(&water_cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let cp_used = eq.telemetry().get(tk::BOILER_CP_USED_J_KG_K).unwrap();
        assert!(
            (cp_used - WATER_CP).abs() < 1e-6,
            "Water config: cp_used={cp_used}, expected water cp={WATER_CP}"
        );

        // Step 2: re-init with Glycol, verify cp_used changes
        let glycol_cfg = EquipmentConfig::from_typed(
            "EB-cp-test".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                eir: EIR,
                capacity_w: CAPACITY_W,
                fluid_type: FluidType::Glycol,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        eq.init(&glycol_cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Glycol,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let cp_used = eq.telemetry().get(tk::BOILER_CP_USED_J_KG_K).unwrap();
        assert!(
            (cp_used - GLYCOL_CP).abs() < 1e-6,
            "Glycol config: cp_used={cp_used}, expected glycol cp={GLYCOL_CP}"
        );

        // Step 3: re-init with Refrigerant, verify cp_used changes
        let refrig_cfg = EquipmentConfig::from_typed(
            "EB-cp-test".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                eir: EIR,
                capacity_w: CAPACITY_W,
                fluid_type: FluidType::Refrigerant,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        eq.init(&refrig_cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Refrigerant,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let cp_used = eq.telemetry().get(tk::BOILER_CP_USED_J_KG_K).unwrap();
        assert!(
            (cp_used - 1_450.0).abs() < 1e-6,
            "Refrigerant config: cp_used={cp_used}, expected refrigerant cp=1450"
        );
    }

    #[test]
    fn electric_boiler_can_accept_mode_override_and_demand_response() {
        let cfg = eb_config(8_000.0, 1.05);
        let eq = ElectricBoiler::new(cfg);
        use hares_control::capabilities::can_accept;
        assert!(can_accept(
            eq.descriptor().control_capabilities,
            &ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            }
        ));
        assert!(can_accept(
            eq.descriptor().control_capabilities,
            &ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(3600.0),
            }
        ));
    }

    #[test]
    fn gas_boiler_can_accept_mode_override_and_demand_response() {
        let cfg = gb_config(10_000.0, 0.80);
        let eq = GasBoiler::new(cfg);
        use hares_control::capabilities::can_accept;
        assert!(can_accept(
            eq.descriptor().control_capabilities,
            &ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            }
        ));
        assert!(can_accept(
            eq.descriptor().control_capabilities,
            &ControlSignal::DemandResponse {
                level: DRLevel::Critical,
                duration_s: Some(1800.0),
            }
        ));
    }

    #[test]
    fn electric_boiler_mode_override_off_forces_off() {
        let cfg = eb_config(8_000.0, 1.05);
        let mut eq = ElectricBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        let mode = eq.update_control(&env);
        assert_eq!(mode, OperatingMode::Off);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "ModeOverride Off must prevent boiler heating"
        );
    }

    #[test]
    fn gas_boiler_mode_override_off_forces_off() {
        let cfg = gb_config(10_000.0, 0.80);
        let mut eq = GasBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        let mode = eq.update_control(&env);
        assert_eq!(mode, OperatingMode::Off);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "ModeOverride Off must prevent gas boiler heating"
        );
    }

    #[test]
    fn electric_boiler_demand_response_grid_emergency_forces_off() {
        let cfg = eb_config(8_000.0, 1.05);
        let mut eq = ElectricBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(3600.0),
        })
        .unwrap();
        let mode = eq.update_control(&env);
        assert_eq!(mode, OperatingMode::Off);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "GridEmergency must prevent boiler heating"
        );
    }

    #[test]
    fn electric_boiler_reactive_power_is_some_zero_at_unity_pf() {
        let cfg = eb_config(8_000.0, 1.05);
        let mut eq = ElectricBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );
        assert_eq!(eq.zip.pf, 1.0);

        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(ports.electrical.load_power_w > 0.0);
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
        assert_eq!(eq.core_output().flows.reactive_power_var, Some(0.0));
        assert_eq!(eq.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("validate_core_contract");
    }

    #[test]
    fn gas_boiler_reactive_power_blended_pf_and_channels_agree() {
        let config = gb_config(20_000.0, 0.8);
        let mut eq = GasBoiler::new(config.clone());
        let mut env = env(18.0);
        eq.init(&config, &env).unwrap();
        eq.pump_w = 0.1;
        eq.hvac.runtime.duty_cycle = 0.5;
        eq.hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;
        env.domains.fluid.set_from(&DomainUpdate {
            domain_id: FLUID,
            zone_temperatures_c: vec![],
            custom_payload: FluidDomainPayload::encode(&[FluidLoopState {
                loop_id: LoopId(1),
                fluid_type: FluidType::Water,
                heating_power_w: 0.0,
                cooling_power_w: 0.0,
                net_power_w: 0.0,
                mean_supply_temp_c: 45.0,
                mean_return_temp_c: 40.0,
            }]),
            interzone_exchanges: Vec::new(),
        });

        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );
        let pf = 0.84_f64;
        assert_eq!(eq.zip.pf, pf);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let p_w = ports.electrical.net_active_w();
        let q = ports.electrical.reactive_power_var;
        let expected = p_w * pf.acos().tan();
        assert!(
            (q - expected).abs() < 1e-9,
            "Q/P must equal tan(acos({pf})): {q} vs {expected}"
        );

        let co_q = eq.core_output().flows.reactive_power_var.expect("Some");
        assert_eq!(
            co_q.to_bits(),
            q.to_bits(),
            "CoreOutput Q must match port Q"
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::REACTIVE_POWER_KVAR)
                .unwrap()
                .to_bits(),
            q.to_bits(),
            "telemetry Q must match port Q"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("validate_core_contract");
    }

    /// Electric boiler circulation-pump draw: `fan_power_w` (same config
    /// surface as the gas boiler) adds a pump draw whenever the boiler
    /// delivers heat, sub-metered via PUMP_POWER_KW, with per-component
    /// reactive power (element pf 1.0 → Q ≡ 0; pump pf 0.84).
    #[test]
    fn electric_boiler_pump_draw_real_and_reactive() {
        const CAPACITY_W: f64 = 8_000.0;
        const EIR: f64 = 1.0;
        const PUMP_W: f64 = 87.0;

        let cfg = EquipmentConfig::from_typed(
            "EB".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                eir: EIR,
                capacity_w: CAPACITY_W,
                fan_power_w: Some(PUMP_W),
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        let cold_env = env(18.0);
        let mut eq = ElectricBoiler::new(cfg.clone());
        eq.init(&cfg, &cold_env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&cold_env);
        eq.step(&cold_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        // Real power: element + pump.
        let expected_w = CAPACITY_W * EIR + PUMP_W;
        let p_w = ports.electrical.net_active_w();
        assert!(
            (p_w - expected_w).abs() < 1e-6,
            "electric boiler draw must include the pump: {p_w} W vs expected {expected_w} W"
        );
        let pump_w = eq.telemetry().get(tk::PUMP_POWER_KW).unwrap();
        assert!(
            (pump_w - PUMP_W).abs() < 1e-6,
            "PUMP_POWER_KW sub-meter must report the pump draw in W; got {pump_w}"
        );

        // Reactive: element Q ≡ 0 (pf 1.0), pump at the loop-pump component
        // (pf 0.84, reactive polynomial sums to 1.0 at nominal voltage).
        let q = ports.electrical.reactive_power_var;
        let expected_q = pump_w * 0.84_f64.acos().tan();
        assert!(
            (q - expected_q).abs() < 1e-9,
            "Q must come from the pump component alone: {q} vs {expected_q}"
        );
        assert_eq!(
            eq.core_output().flows.reactive_power_var.map(f64::to_bits),
            Some(q.to_bits()),
            "CoreOutput Q must match port Q"
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::REACTIVE_POWER_KVAR)
                .map(f64::to_bits),
            Some(q.to_bits()),
            "telemetry Q must match port Q"
        );

        // Off: no thermal output → no pump draw, Q back to zero.
        let warm_env = env(25.0);
        eq.update_control(&warm_env);
        let mut off_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&warm_env, Duration::from_secs(60), &mut off_ports)
            .unwrap();
        assert_eq!(off_ports.electrical.load_power_w, 0.0);
        assert_eq!(eq.telemetry().get(tk::PUMP_POWER_KW), Some(0.0));
        assert_eq!(off_ports.electrical.reactive_power_var, 0.0);
    }

    struct ElectricBoilerStep {
        pump_w: f64,
        total_w: f64,
        reactive_var: f64,
        unserved_w: f64,
        nominal_w: Option<f64>,
    }

    /// A fired electric boiler (8 kW element, 200 W pump, eir 1.0) on
    /// `bus`, stepped once at 300 s.
    fn stepped_electric_boiler(
        env: &EnvironmentState,
        bus: BusId,
        duty: f64,
    ) -> ElectricBoilerStep {
        stepped_electric_boiler_at_resolution(env, bus, duty, 300)
    }

    /// A fired electric boiler driven by an explicit solver request at a
    /// fixed timestep resolution.
    fn stepped_electric_boiler_at_resolution(
        env: &EnvironmentState,
        bus: BusId,
        duty: f64,
        resolution_s: u64,
    ) -> ElectricBoilerStep {
        let mut step_env = env.clone();
        step_env.time_res = ChronoDuration::seconds(resolution_s as i64);
        let mut cfg = eb_config_with_fraction(8_000.0, 1.0, None, Some(200.0));
        cfg.electrical_bus_id = bus;
        let mut eq = ElectricBoiler::new(cfg.clone());
        eq.init(&cfg, &step_env).unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: duty * 8_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&step_env), OperatingMode::Heating);
        eq.step(&step_env, Duration::from_secs(resolution_s), &mut ports)
            .unwrap();
        let electrical = ports.electrical_on_bus(bus).unwrap();
        ElectricBoilerStep {
            pump_w: eq.telemetry().get(tk::PUMP_POWER_KW).unwrap(),
            total_w: electrical.net_active_w(),
            reactive_var: electrical.reactive_power_var,
            unserved_w: electrical.switchover_unserved_w,
            nominal_w: eq.nominal_electric_draw_w(),
        }
    }

    struct GasBoilerStep {
        electric_w: f64,
        reactive_var: f64,
        jacket_w: f64,
        fuel_w: f64,
        thermal_w: f64,
        unserved_w: f64,
    }

    /// A fired gas boiler (20 kW, AFUE 0.8, 150 W pump) on `bus`, stepped
    /// once at 300 s.
    fn stepped_gas_boiler(env: &EnvironmentState, bus: BusId, plr: f64) -> GasBoilerStep {
        stepped_gas_boiler_at_resolution(env, bus, plr, 300)
    }

    /// A fired gas boiler driven by an explicit solver request at a fixed
    /// timestep resolution.
    fn stepped_gas_boiler_at_resolution(
        env: &EnvironmentState,
        bus: BusId,
        plr: f64,
        resolution_s: u64,
    ) -> GasBoilerStep {
        let mut step_env = env.clone();
        step_env.time_res = ChronoDuration::seconds(resolution_s as i64);
        let mut cfg = gb_config_with_fraction(20_000.0, 0.8, None, Some(150.0));
        cfg.electrical_bus_id = bus;
        let mut eq = GasBoiler::new(cfg.clone());
        eq.init(&cfg, &step_env).unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: plr * 20_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&step_env), OperatingMode::Heating);
        eq.step(&step_env, Duration::from_secs(resolution_s), &mut ports)
            .unwrap();
        let t = eq.telemetry();
        let electrical = ports.electrical_on_bus(bus).unwrap();
        GasBoilerStep {
            electric_w: t.get(tk::ELECTRIC_KW).unwrap(),
            reactive_var: electrical.reactive_power_var,
            jacket_w: t.get(tk::JACKET_LOSS_W).unwrap(),
            fuel_w: t.get(tk::FUEL_INPUT_W).unwrap(),
            thermal_w: t.get(tk::THERMAL_OUTPUT_W).unwrap(),
            unserved_w: electrical.switchover_unserved_w,
        }
    }

    /// The electric boiler's circulation pump scales linearly with duty:
    /// pump draw, reactive power, and the total electrical draw are the duty
    /// share of the full-capacity values, and an idle step draws nothing.
    #[test]
    fn electric_boiler_pump_scales_linearly_with_duty() {
        const CAPACITY_W: f64 = 8_000.0;
        const PUMP_W: f64 = 200.0;
        let env = env(18.0);

        let full = stepped_electric_boiler(&env, BusId::MAIN, 1.0);
        assert!(
            (full.pump_w - PUMP_W).abs() < 1e-9,
            "full duty draws the rated pump: {} vs {PUMP_W}",
            full.pump_w
        );

        let quarter = stepped_electric_boiler(&env, BusId::MAIN, 0.25);
        assert!(
            (quarter.pump_w - 0.25 * PUMP_W).abs() < 1e-9,
            "the pump draw must scale with duty: {} vs {}",
            quarter.pump_w,
            0.25 * PUMP_W
        );
        assert!(
            (quarter.total_w - (0.25 * CAPACITY_W + quarter.pump_w)).abs() < 1e-9,
            "the total draw is the duty-scaled element plus the duty-scaled pump: \
             {} vs {}",
            quarter.total_w,
            0.25 * CAPACITY_W + quarter.pump_w
        );
        let expected_q = quarter.pump_w * 0.84_f64.acos().tan();
        assert!(
            (quarter.reactive_var - expected_q).abs() < 1e-9,
            "reactive power must ride the duty-scaled pump: {} vs {expected_q}",
            quarter.reactive_var
        );
        assert!(
            (quarter.nominal_w.unwrap() - 0.25 * (CAPACITY_W + PUMP_W)).abs() < 1e-9,
            "the nominal component weight must scale with duty exactly once"
        );

        let off = stepped_electric_boiler(&env, BusId::MAIN, 0.0);
        assert_eq!(off.pump_w, 0.0, "an idle step draws no pump power");
        assert_eq!(off.total_w, 0.0);
        assert_eq!(off.reactive_var, 0.0);
        assert_eq!(off.nominal_w, None);
    }

    /// Duty, the pump-motor row's sub-nominal voltage response, and the
    /// bus's energized fraction each scale the electric boiler's pump
    /// exactly once: the draw is linear in duty and availability at a
    /// fixed voltage, and a sagged bus strictly reduces it. The boiler
    /// sits on a declared sub-bus following the main bus, the multi-bus
    /// shape production steps.
    #[test]
    fn electric_boiler_pump_composes_duty_voltage_and_availability_exactly_once() {
        let mut nominal_env = env(18.0);
        nominal_env.grid.sub_buses = vec![SubBusGridState::new(BusId(1))];

        let mut sagged_env = nominal_env.clone();
        sagged_env.grid.voltage_pu = 0.9;

        // An immediate island transfer energizes the bus for a quarter of
        // the outage's first step at the same 0.9 pu voltage.
        let mut partial_sagged_env = sagged_env.clone();
        partial_sagged_env.grid.voltage_pu = 0.0;
        partial_sagged_env.grid.island_bus_voltage_pu = Some(0.9);
        partial_sagged_env.grid.main_energized_fraction = 0.25;

        let nominal_full = stepped_electric_boiler(&nominal_env, BusId(1), 1.0);
        let nominal_half = stepped_electric_boiler(&nominal_env, BusId(1), 0.5);
        let sagged_full = stepped_electric_boiler(&sagged_env, BusId(1), 1.0);
        let sagged_half = stepped_electric_boiler(&sagged_env, BusId(1), 0.5);
        let partial = stepped_electric_boiler(&partial_sagged_env, BusId(1), 0.5);

        assert!(
            (nominal_half.pump_w - 0.5 * nominal_full.pump_w).abs() < 1e-9,
            "duty scales the pump exactly once at nominal voltage"
        );
        assert!(
            (nominal_half.nominal_w.unwrap() - 0.5 * nominal_full.nominal_w.unwrap()).abs() < 1e-9,
            "duty scales the nominal component weight exactly once"
        );
        assert!(
            (sagged_half.pump_w - 0.5 * sagged_full.pump_w).abs() < 1e-9,
            "duty scales the pump exactly once on a sagged bus"
        );
        assert!(
            (sagged_half.reactive_var - 0.5 * sagged_full.reactive_var).abs() < 1e-9,
            "duty scales reactive power exactly once on a sagged bus"
        );
        assert!(
            sagged_full.pump_w < nominal_full.pump_w,
            "the deep-sag row must reduce the pump motor's draw: \
             {} vs {}",
            sagged_full.pump_w,
            nominal_full.pump_w
        );
        assert!(
            (partial.pump_w - 0.25 * sagged_half.pump_w).abs() < 1e-9,
            "the energized fraction scales the pump exactly once: {} vs {}",
            partial.pump_w,
            0.25 * sagged_half.pump_w
        );
        assert!(
            (partial.reactive_var - 0.25 * sagged_half.reactive_var).abs() < 1e-9,
            "the energized fraction scales reactive power exactly once"
        );
        assert!(
            (partial.unserved_w - (sagged_half.total_w - partial.total_w)).abs() < 1e-9,
            "served and unserved active power partition the same duty- and voltage-scaled draw"
        );
        assert_eq!(
            partial.nominal_w, sagged_half.nominal_w,
            "availability must not rescale the nominal component weight"
        );
    }

    /// The gas boiler's circulation pump scales linearly with PLR: active
    /// draw, reactive power, and the jacket loss (which absorbs the pump's
    /// electric dissipation) are the PLR share of the full values, and an
    /// idle step loses nothing.
    #[test]
    fn gas_boiler_pump_scales_linearly_with_plr() {
        const PUMP_W: f64 = 150.0;
        let env = env(18.0);

        let full = stepped_gas_boiler(&env, BusId::MAIN, 1.0);
        assert!(
            (full.electric_w - PUMP_W).abs() < 1e-9,
            "full PLR draws the rated pump: {} vs {PUMP_W}",
            full.electric_w
        );

        let quarter = stepped_gas_boiler(&env, BusId::MAIN, 0.25);
        assert!(
            (quarter.electric_w - 0.25 * PUMP_W).abs() < 1e-9,
            "the pump draw must scale with PLR: {} vs {}",
            quarter.electric_w,
            0.25 * PUMP_W
        );
        let expected_q = quarter.electric_w * 0.84_f64.acos().tan();
        assert!(
            (quarter.reactive_var - expected_q).abs() < 1e-9,
            "reactive power must ride the PLR-scaled pump: {} vs {expected_q}",
            quarter.reactive_var
        );
        let expected_jacket = (quarter.fuel_w - quarter.thermal_w)
            * (1.0 - DEFAULT_GAS_BOILER_FLUE_LOSS_FRACTION)
            + quarter.electric_w;
        assert!(
            (quarter.jacket_w - expected_jacket).abs() < 1e-9,
            "the jacket loss must carry the PLR-scaled pump draw: {} vs {expected_jacket}",
            quarter.jacket_w
        );

        let off = stepped_gas_boiler(&env, BusId::MAIN, 0.0);
        assert_eq!(off.electric_w, 0.0, "an idle step draws no pump power");
        assert_eq!(off.reactive_var, 0.0);
        assert_eq!(off.jacket_w, 0.0);
    }

    /// PLR, the pump-motor row's sub-nominal voltage response, and the
    /// bus's energized fraction each scale the gas boiler's pump exactly
    /// once, and the jacket loss rides the served pump draw.
    #[test]
    fn gas_boiler_pump_composes_plr_voltage_and_availability_exactly_once() {
        let mut nominal_env = env(18.0);
        nominal_env.grid.sub_buses = vec![SubBusGridState::new(BusId(1))];

        let mut sagged_env = nominal_env.clone();
        sagged_env.grid.voltage_pu = 0.9;

        // The same immediate-transfer shape at 0.9 pu island voltage.
        let mut partial_sagged_env = sagged_env.clone();
        partial_sagged_env.grid.voltage_pu = 0.0;
        partial_sagged_env.grid.island_bus_voltage_pu = Some(0.9);
        partial_sagged_env.grid.main_energized_fraction = 0.25;

        let nominal_full = stepped_gas_boiler(&nominal_env, BusId(1), 1.0);
        let nominal_half = stepped_gas_boiler(&nominal_env, BusId(1), 0.5);
        let sagged_full = stepped_gas_boiler(&sagged_env, BusId(1), 1.0);
        let sagged_half = stepped_gas_boiler(&sagged_env, BusId(1), 0.5);
        let partial = stepped_gas_boiler(&partial_sagged_env, BusId(1), 0.5);

        assert!(
            (nominal_half.electric_w - 0.5 * nominal_full.electric_w).abs() < 1e-9,
            "PLR scales the pump exactly once at nominal voltage"
        );
        assert!(
            (sagged_half.electric_w - 0.5 * sagged_full.electric_w).abs() < 1e-9,
            "PLR scales the pump exactly once on a sagged bus: {} vs {} (full {})",
            sagged_half.electric_w,
            0.5 * sagged_full.electric_w,
            sagged_full.electric_w
        );
        assert!(
            (sagged_half.reactive_var - 0.5 * sagged_full.reactive_var).abs() < 1e-9,
            "PLR scales reactive power exactly once on a sagged bus"
        );
        assert!(
            sagged_full.electric_w < nominal_full.electric_w,
            "the deep-sag row must reduce the pump motor's draw: {} vs {}",
            sagged_full.electric_w,
            nominal_full.electric_w
        );
        assert!(
            (partial.electric_w - 0.25 * sagged_half.electric_w).abs() < 1e-9,
            "the energized fraction scales the pump exactly once: {} vs {}",
            partial.electric_w,
            0.25 * sagged_half.electric_w
        );
        assert!(
            (partial.reactive_var - 0.25 * sagged_half.reactive_var).abs() < 1e-9,
            "the energized fraction scales reactive power exactly once"
        );
        assert!(
            (partial.unserved_w - (sagged_half.electric_w - partial.electric_w)).abs() < 1e-9,
            "served and unserved active power partition the same PLR- and voltage-scaled draw: \
             unserved {} W, full {} W, served {} W",
            partial.unserved_w,
            sagged_half.electric_w,
            partial.electric_w
        );
        let expected_jacket = (partial.fuel_w - partial.thermal_w)
            * (1.0 - DEFAULT_GAS_BOILER_FLUE_LOSS_FRACTION)
            + partial.electric_w;
        assert!(
            (partial.jacket_w - expected_jacket).abs() < 1e-9,
            "the jacket loss must carry the served pump draw: {} vs {expected_jacket}",
            partial.jacket_w
        );
    }

    /// The electric boiler's pump scales with the solver-set duty at every
    /// timestep resolution, with no discontinuity at the 300 s boundary.
    #[test]
    fn electric_boiler_pump_scales_with_duty_across_timestep_resolutions() {
        const CAPACITY_W: f64 = 8_000.0;
        const PUMP_W: f64 = 200.0;
        let base_env = env(18.0);
        for resolution_s in [60, 240, 300] {
            for duty in [0.25, 1.0, 0.0] {
                let step = stepped_electric_boiler_at_resolution(
                    &base_env,
                    BusId::MAIN,
                    duty,
                    resolution_s,
                );
                let expected_pump_w = PUMP_W * duty;
                assert!(
                    (step.pump_w - expected_pump_w).abs() < 1e-9,
                    "at {resolution_s} s, duty {duty} must draw {expected_pump_w} W, got {}",
                    step.pump_w
                );
                assert!(
                    (step.total_w - (CAPACITY_W * duty + expected_pump_w)).abs() < 1e-9,
                    "at {resolution_s} s, duty {duty} must draw element plus pump"
                );
                let expected_q = expected_pump_w * 0.84_f64.acos().tan();
                assert!(
                    (step.reactive_var - expected_q).abs() < 1e-9,
                    "at {resolution_s} s, duty {duty} must carry the pump's reactive draw"
                );
                let expected_nominal = (duty > 0.0).then_some(duty * (CAPACITY_W + PUMP_W));
                match expected_nominal {
                    Some(expected) => assert!(
                        (step.nominal_w.unwrap() - expected).abs() < 1e-9,
                        "at {resolution_s} s, duty {duty} must keep the nominal weight duty-scaled"
                    ),
                    None => assert_eq!(
                        step.nominal_w, None,
                        "at {resolution_s} s, an idle step reports no nominal draw"
                    ),
                }
            }
        }
    }

    /// The gas boiler's pump scales with the solver-set PLR at every timestep
    /// resolution, with no discontinuity at the 300 s boundary.
    #[test]
    fn gas_boiler_pump_scales_with_plr_across_timestep_resolutions() {
        const PUMP_W: f64 = 150.0;
        let base_env = env(18.0);
        for resolution_s in [60, 240, 300] {
            for plr in [0.25, 1.0, 0.0] {
                let step =
                    stepped_gas_boiler_at_resolution(&base_env, BusId::MAIN, plr, resolution_s);
                let expected_electric_w = PUMP_W * plr;
                assert!(
                    (step.electric_w - expected_electric_w).abs() < 1e-9,
                    "at {resolution_s} s, PLR {plr} must draw {expected_electric_w} W, got {}",
                    step.electric_w
                );
                let expected_q = expected_electric_w * 0.84_f64.acos().tan();
                assert!(
                    (step.reactive_var - expected_q).abs() < 1e-9,
                    "at {resolution_s} s, PLR {plr} must carry the pump's reactive draw"
                );
                let expected_jacket = (step.fuel_w - step.thermal_w)
                    * (1.0 - DEFAULT_GAS_BOILER_FLUE_LOSS_FRACTION)
                    + step.electric_w;
                assert!(
                    (step.jacket_w - expected_jacket).abs() < 1e-9,
                    "at {resolution_s} s, PLR {plr} jacket loss must carry the served pump draw"
                );
            }
        }
    }

    /// The transient ideal request is consumed by a successful step and is
    /// cleared on the early control-error exit, checkpoint restore, and the
    /// warm-up stochastic reset for both boiler variants.
    #[test]
    fn boiler_ideal_request_clears_on_step_error_restore_and_reset() {
        let environment = env(18.0);
        macro_rules! assert_request_clears {
            ($eq:expr) => {{
                let eq = &mut $eq;
                eq.hvac.runtime.ideal_capacity_request_w = Some(0.0);
                eq.step(
                    &environment,
                    Duration::from_secs(60),
                    &mut PortSlots::from_declarations(eq.ports()),
                )
                .unwrap();
                assert!(
                    eq.hvac.runtime.ideal_capacity_request_w.is_none(),
                    "a completed step must consume the ideal request"
                );

                let state = eq.save_state().unwrap();
                eq.hvac.runtime.ideal_capacity_request_w = Some(0.0);
                eq.hvac
                    .record_control_error(HaresError::Equipment("parked test error".to_string()));
                assert!(
                    eq.step(
                        &environment,
                        Duration::from_secs(60),
                        &mut PortSlots::from_declarations(eq.ports()),
                    )
                    .is_err(),
                    "the parked control error must fail the step"
                );
                assert!(
                    eq.hvac.runtime.ideal_capacity_request_w.is_none(),
                    "the early control-error exit must clear the ideal request"
                );

                eq.hvac.runtime.ideal_capacity_request_w = Some(0.0);
                eq.hvac.control_forced_off = true;
                eq.load_state(&state).unwrap();
                assert!(
                    eq.hvac.runtime.ideal_capacity_request_w.is_none(),
                    "checkpoint restore must clear the ideal request"
                );
                assert!(
                    !eq.hvac.control_forced_off,
                    "checkpoint restore must clear the prepared forced-off cache"
                );

                eq.hvac.runtime.ideal_capacity_request_w = Some(0.0);
                Equipment::reset_stochastic_state(eq);
                assert!(
                    eq.hvac.runtime.ideal_capacity_request_w.is_none(),
                    "the warm-up reset must clear the ideal request"
                );
            }};
        }

        let electric_cfg = eb_config(8_000.0, 1.0);
        let mut electric = ElectricBoiler::new(electric_cfg.clone());
        electric.init(&electric_cfg, &environment).unwrap();
        assert_request_clears!(electric);

        let gas_cfg = gb_config(10_000.0, 0.8);
        let mut gas = GasBoiler::new(gas_cfg.clone());
        gas.init(&gas_cfg, &environment).unwrap();
        assert_request_clears!(gas);
    }

    #[test]
    fn gas_boiler_reactive_power_zero_when_off() {
        let config = gb_config(20_000.0, 0.8);
        let mut eq = GasBoiler::new(config.clone());
        let mut env = env(25.0);
        eq.init(&config, &env).unwrap();
        env.domains.fluid.set_from(&DomainUpdate {
            domain_id: FLUID,
            zone_temperatures_c: vec![],
            custom_payload: FluidDomainPayload::encode(&[FluidLoopState {
                loop_id: LoopId(1),
                fluid_type: FluidType::Water,
                heating_power_w: 0.0,
                cooling_power_w: 0.0,
                net_power_w: 0.0,
                mean_supply_temp_c: 45.0,
                mean_return_temp_c: 40.0,
            }]),
            interzone_exchanges: Vec::new(),
        });

        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(ports.electrical.load_power_w, 0.0);
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
        assert_eq!(
            eq.core_output().flows.reactive_power_var,
            Some(0.0),
            "off equipment must report Some(0.0)"
        );
    }

    #[test]
    fn gas_boiler_ebm_efficiency_matches_inverse_eir_max_after_init() {
        // AFUE=0.80 → eir_max = 1/0.80 = 1.25 → EBM COP = 1/1.25 = 0.80.
        // Verifies that GasBoiler::init() populates eir_by_stage with eir_max
        // so the EBM reads the correct EIR, not the empty-vec fallback of 1.0.
        let cfg = gb_config(10_000.0, 0.80);
        let mut eq = GasBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.hvac.config.zone_capacitance_j_per_k = 7200000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let expected_eir_max = 1.0 / 0.80;
        let expected_efficiency = 1.0 / expected_eir_max;
        let actual = eq.telemetry().get(tk::EBM_EFFICIENCY).unwrap();
        assert!(
            (actual - expected_efficiency).abs() < 1e-9,
            "GasBoiler EBM efficiency should be 1/eir_max = 1/{expected_eir_max} = {expected_efficiency}, got {actual}"
        );
    }

    #[test]
    fn electric_boiler_ebm_efficiency_matches_inverse_eir_after_init() {
        // EIR=1.05 → EBM COP = 1/1.05.
        // Verifies that ElectricBoiler::init() populates eir_by_stage with
        // the configured EIR so the EBM uses the correct value, not the
        // empty-vec fallback of 1.0.
        let cfg = eb_config(8_000.0, 1.05);
        let mut eq = ElectricBoiler::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.hvac.config.zone_capacitance_j_per_k = 7200000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let expected_efficiency = 1.0 / 1.05;
        let actual = eq.telemetry().get(tk::EBM_EFFICIENCY).unwrap();
        assert!(
            (actual - expected_efficiency).abs() < 1e-9,
            "ElectricBoiler EBM efficiency should be 1/1.05 = {expected_efficiency}, got {actual}"
        );
    }

    /// Port declarations are truthful: `init` sets the fluid port's declared
    /// fluid type from the configured `fluid_type`, where it already sets the
    /// port's loop id, so a glycol boiler declares a glycol loop and the
    /// default configuration declares water.
    #[test]
    fn boiler_port_declares_configured_fluid_type() {
        let env = env(18.0);

        // Electric boiler configured Glycol.
        let cfg = EquipmentConfig::from_typed(
            "EB".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                fluid_type: FluidType::Glycol,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        let mut eq = ElectricBoiler::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let fluid_ports: Vec<_> = eq
            .ports()
            .iter()
            .filter(|p| p.port_type == hares_types::PortType::Fluid)
            .collect();
        assert_eq!(fluid_ports.len(), 1);
        assert_eq!(
            fluid_ports[0].fluid_type,
            Some(FluidType::Glycol),
            "an electric boiler configured Glycol must declare a Glycol fluid port after init"
        );

        // Electric boiler, default configuration: Water.
        let cfg = eb_config(8_000.0, 1.05);
        let mut eq = ElectricBoiler::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let fluid_ports: Vec<_> = eq
            .ports()
            .iter()
            .filter(|p| p.port_type == hares_types::PortType::Fluid)
            .collect();
        assert_eq!(fluid_ports[0].fluid_type, Some(FluidType::Water));

        // Gas boiler configured Glycol.
        let cfg = EquipmentConfig::from_typed(
            "GB".to_string(),
            "Gas Boiler".to_string(),
            GasBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                fluid_type: FluidType::Glycol,
                ..GasBoilerConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasBoiler::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let fluid_ports: Vec<_> = eq
            .ports()
            .iter()
            .filter(|p| p.port_type == hares_types::PortType::Fluid)
            .collect();
        assert_eq!(fluid_ports.len(), 1);
        assert_eq!(
            fluid_ports[0].fluid_type,
            Some(FluidType::Glycol),
            "a gas boiler configured Glycol must declare a Glycol fluid port after init"
        );

        // Gas boiler, default configuration: Water.
        let cfg = gb_config(8_000.0, 0.95);
        let mut eq = GasBoiler::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let fluid_ports: Vec<_> = eq
            .ports()
            .iter()
            .filter(|p| p.port_type == hares_types::PortType::Fluid)
            .collect();
        assert_eq!(fluid_ports[0].fluid_type, Some(FluidType::Water));
    }

    /// A gas boiler carries its configured combustion fuel onto its
    /// descriptor, its fuel port, and its `CoreOutput`, and restores the
    /// same fuel from a checkpoint.
    #[test]
    fn gas_boiler_carries_configured_combustion_fuel() {
        let cfg = EquipmentConfig::from_typed(
            "GB".to_string(),
            "Gas Boiler".to_string(),
            GasBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                afue: 0.88,
                capacity_w: 15_000.0,
                fuel_type: FuelType::Oil,
                ..GasBoilerConfig::default()
            },
        )
        .unwrap();
        let env = env(18.0);
        let mut eq = GasBoiler::new(cfg.clone());
        assert_eq!(
            eq.descriptor().fuel,
            FuelType::Oil,
            "construction exposes the configured fuel before initialization"
        );
        eq.init(&cfg, &env).unwrap();
        assert_eq!(eq.descriptor().fuel, FuelType::Oil);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.fuel.get(FuelType::Oil) > 0.0,
            "the burner's fuel port carries the configured oil"
        );
        assert_eq!(
            ports.fuel.get(FuelType::Gas),
            0.0,
            "the burner must not report gas when it burns oil"
        );
        assert_eq!(
            eq.core_output()
                .flows
                .fuel_w
                .expect("a firing boiler publishes a fuel flow")
                .fuel_type,
            FuelType::Oil
        );

        let state = eq.save_state().unwrap();
        let mut restored = GasBoiler::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(restored.descriptor().fuel, FuelType::Oil);
        assert_eq!(
            restored
                .core_output()
                .flows
                .fuel_w
                .expect("the restored output carries a fuel flow")
                .fuel_type,
            FuelType::Oil,
            "a checkpoint restore keeps the configured combustion fuel"
        );
    }

    /// The combustion config refuses the electric and no-fuel variants at
    /// init, naming the rejected fuel.
    #[test]
    fn gas_boiler_rejects_electric_and_no_fuel() {
        for fuel in [FuelType::Electric, FuelType::None] {
            let cfg = EquipmentConfig::from_typed(
                "GB".to_string(),
                "Gas Boiler".to_string(),
                GasBoilerConfig {
                    zone_id: Some(1),
                    loop_id: Some(1),
                    afue: 0.88,
                    capacity_w: 15_000.0,
                    fuel_type: fuel,
                    ..GasBoilerConfig::default()
                },
            )
            .unwrap();
            let mut eq = GasBoiler::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(18.0))
                .expect_err("a non-combustion fuel is rejected at init");
            assert!(err.to_string().contains("fuel_type"), "{err}");
            assert!(err.to_string().contains(&format!("{fuel:?}")), "{err}");
        }
    }

    /// Both boiler types reject a negative circulation-pump `fan_power_w` at
    /// init so pump telemetry cannot go negative or subtract zone jacket heat,
    /// while preserving `0.0` (no pump draw).
    #[test]
    fn boilers_reject_negative_pump_power_and_preserve_zero() {
        let test_env = env(18.0);

        let neg_gas = EquipmentConfig::from_typed(
            "GB".to_string(),
            "Gas Boiler".to_string(),
            GasBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                capacity_w: 20_000.0,
                afue: 0.80,
                fan_power_w: Some(-150.0),
                ..GasBoilerConfig::default()
            },
        )
        .unwrap();
        let mut gas_boiler = GasBoiler::new(neg_gas.clone());
        let err = gas_boiler
            .init(&neg_gas, &test_env)
            .expect_err("a negative pump fan_power_w must fail gas boiler init");
        assert!(err.to_string().contains("fan_power_w"), "{err}");

        let neg_electric = EquipmentConfig::from_typed(
            "EB".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                capacity_w: 20_000.0,
                eir: 1.0,
                fan_power_w: Some(-150.0),
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        let mut electric_boiler = ElectricBoiler::new(neg_electric.clone());
        let err = electric_boiler
            .init(&neg_electric, &test_env)
            .expect_err("a negative pump fan_power_w must fail electric boiler init");
        assert!(err.to_string().contains("fan_power_w"), "{err}");

        let zero_gas = EquipmentConfig::from_typed(
            "GB0".to_string(),
            "Gas Boiler".to_string(),
            GasBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(1),
                capacity_w: 20_000.0,
                afue: 0.80,
                fan_power_w: Some(0.0),
                ..GasBoilerConfig::default()
            },
        )
        .unwrap();
        let mut zero_boiler = GasBoiler::new(zero_gas.clone());
        zero_boiler
            .init(&zero_gas, &test_env)
            .expect("zero pump fan_power_w must remain valid");
        zero_boiler.update_control(&test_env);
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        zero_boiler
            .step(&test_env, Duration::from_secs(60), &mut ports)
            .expect("zero pump gas boiler steps");
        assert_eq!(zero_boiler.telemetry().get(tk::ELECTRIC_KW).unwrap(), 0.0);
        assert!(zero_boiler.telemetry().get(tk::JACKET_LOSS_W).unwrap() > 0.0);
        assert_eq!(ports.electrical.net_active_w(), 0.0);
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

    /// Both boiler types route `Equipment::prepare_control` through the shared
    /// heating preparation: each resolves its schedule pair once through trait
    /// dispatch so the pre-dispatch `ideal_target()` reads the fresh setpoint.
    #[test]
    fn boiler_types_prepare_control_resolve_the_schedule_once_through_trait_dispatch() {
        let mut e = env(18.0);
        e.time_res = ChronoDuration::seconds(900);

        let eb_cfg = eb_config(10_000.0, 1.0);
        let mut eb = ElectricBoiler::new(eb_cfg.clone());
        eb.init(&eb_cfg, &e).unwrap();
        let gb_cfg = gb_config(10_000.0, 0.8);
        let mut gb = GasBoiler::new(gb_cfg.clone());
        gb.init(&gb_cfg, &e).unwrap();

        eb.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        gb.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![22.0, 22.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });

        Equipment::prepare_control(&mut eb, &e);
        Equipment::prepare_control(&mut eb, &e);
        Equipment::prepare_control(&mut gb, &e);
        Equipment::prepare_control(&mut gb, &e);

        assert_eq!(
            shared_source_cursor(&eb.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "ElectricBoiler must resolve its schedule once per timestep"
        );
        assert_eq!(eb.ideal_target().map(|(_, sp)| sp), Some(21.0));
        assert_eq!(
            shared_source_cursor(&gb.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "GasBoiler must resolve its schedule once per timestep"
        );
        assert_eq!(gb.ideal_target().map(|(_, sp)| sp), Some(22.0));
    }

    /// A schedule read error in preparation fails the committing pass closed:
    /// it returns Off without re-reading the schedule or moving the FSM.
    #[test]
    fn electric_boiler_control_error_in_prepare_control_fails_the_commit_closed() {
        let cfg = eb_config(10_000.0, 1.0);
        let e = env(18.0);
        let mut eq = ElectricBoiler::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // Heating resolves but cooling errors: the pair is partial, so
        // preparation records the error and leaves its marker unset.
        eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        eq.hvac.thermostat_fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(Vec::<f64>::new()),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });

        eq.prepare_control(&e);
        assert!(
            eq.hvac.has_control_error(),
            "preparation must park the cooling schedule read failure"
        );
        let mode_before = eq.hvac.thermostat_fsm.mode;

        assert_eq!(
            eq.update_control(&e),
            OperatingMode::Off,
            "a recorded preparation error must fail the commit closed"
        );
        assert_eq!(eq.operating_mode, OperatingMode::Off);
        assert_eq!(eq.hvac.runtime.duty_cycle, 0.0);
        assert_eq!(eq.hvac.thermostat_fsm.mode, mode_before);
        assert_eq!(
            shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "update_control must not re-read the schedule after a failed preparation"
        );
    }

    /// A forced-off commit clears the schedule marker preparation left, so a
    /// direct commit at the same instant re-reads the source rather than
    /// reusing the stale resolution.
    #[test]
    fn forced_off_commit_clears_the_prepared_schedule_before_the_next_commit() {
        macro_rules! assert_forced_off_clears {
            ($label:literal, $new:expr, $cfg:expr) => {{
                let cfg = $cfg;
                let e = env(18.0);
                let mut eq = $new(cfg.clone());
                eq.init(&cfg, &e).unwrap();
                eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
                    data: std::sync::Arc::from(vec![21.0, 21.5, 22.0]),
                    cursor: 0,
                    boundary: BoundaryPolicy::Clamp,
                });
                eq.prepare_control(&e);
                assert_eq!(
                    shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
                    1,
                    "{}: fixture must resolve the initial schedule",
                    $label
                );

                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                })
                .unwrap();
                assert_eq!(eq.update_control(&e), OperatingMode::Off);
                eq.apply_control(&ControlSignal::ModeOverrideRelease)
                    .unwrap();
                assert_eq!(eq.update_control(&e), OperatingMode::Heating);
                assert_eq!(
                    shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
                    2,
                    "{}: the forced-off commit must not leave a reusable marker",
                    $label
                );
            }};
        }
        assert_forced_off_clears!("electric", ElectricBoiler::new, eb_config(10_000.0, 1.0));
        assert_forced_off_clears!("gas", GasBoiler::new, gb_config(10_000.0, 0.8));
    }

    /// Restoring a checkpoint replaces the run's transient control state, so
    /// an unconsumed preparation error from the replaced run must not force
    /// the restored boiler off.
    #[test]
    fn checkpoint_restore_drops_a_parked_preparation_error() {
        macro_rules! assert_restore_drops_error {
            ($label:literal, $new:expr, $cfg:expr) => {{
                let cfg = $cfg;
                let e = env(18.0);
                let mut eq = $new(cfg.clone());
                eq.init(&cfg, &e).unwrap();
                let checkpoint = eq.save_state().unwrap();
                eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
                    data: std::sync::Arc::from(Vec::<f64>::new()),
                    cursor: 0,
                    boundary: BoundaryPolicy::Error,
                });
                eq.prepare_control(&e);
                assert!(
                    eq.hvac.has_control_error(),
                    "{}: fixture must park a preparation error",
                    $label
                );

                eq.load_state(&checkpoint).unwrap();
                eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
                    data: std::sync::Arc::from(vec![21.0]),
                    cursor: 0,
                    boundary: BoundaryPolicy::Clamp,
                });
                assert!(
                    !eq.hvac.has_control_error(),
                    "{}: restore must drop the replaced run's error",
                    $label
                );
                assert_eq!(
                    eq.update_control(&e),
                    OperatingMode::Heating,
                    "{}: the restored unit resumes ordinary control",
                    $label
                );
            }};
        }
        assert_restore_drops_error!("electric", ElectricBoiler::new, eb_config(10_000.0, 1.0));
        assert_restore_drops_error!("gas", GasBoiler::new, gb_config(10_000.0, 0.8));
    }

    fn step_boiler(eq: &mut dyn Equipment, env: &EnvironmentState, secs: u64) {
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            fluid: vec![hares_types::FluidAccumulator::new(
                LoopId(1),
                FluidType::Water,
            )],
            ..PortSlots::default()
        };
        eq.step(env, Duration::from_secs(secs), &mut ports).unwrap();
    }

    #[test]
    fn checkpoint_version_is_pinned_at_six() {
        assert_eq!(BOILER_CHECKPOINT_VERSION, 6);
        assert_eq!(<ElectricBoiler as Equipment>::checkpoint_version(), 6);
        assert_eq!(<GasBoiler as Equipment>::checkpoint_version(), 6);
    }

    fn corrupt_boiler_checkpoint(
        source: &ElectricBoiler,
        valid: &[u8],
        mutate: impl FnOnce(&mut BoilerState),
    ) -> Vec<u8> {
        let mut state: BoilerState = load_versioned(
            valid,
            BOILER_CHECKPOINT_VERSION,
            "Electric Boiler",
            source.descriptor().id,
        )
        .unwrap();
        mutate(&mut state);
        try_save_versioned(&state, BOILER_CHECKPOINT_VERSION, "Boiler").unwrap()
    }

    #[test]
    fn corrupt_checkpoint_is_rejected_without_mutating_state() {
        let source_cfg = eb_config(8_000.0, 1.0);
        let env = env(18.0);
        let mut source = ElectricBoiler::new(source_cfg.clone());
        source.init(&source_cfg, &env).unwrap();
        let valid = source.save_state().unwrap();

        let corrupt = vec![
            (
                "configured band out of range",
                corrupt_boiler_checkpoint(&source, &valid, |state| {
                    state.controller =
                        HvacControllerSnapshot::new(state.controller.metadata(), 0.0);
                    state.thermostat_hysteresis_c = 0.0;
                }),
            ),
            (
                "runtime event band out of range",
                corrupt_boiler_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = Some(RuntimeSetpointOverride {
                        heating_c: Some(19.0),
                        cooling_c: None,
                        deadband_c: Some(0.05),
                    });
                    state.thermostat_hysteresis_c = 0.05;
                }),
            ),
            (
                "active hysteresis disagrees with the restored bands",
                corrupt_boiler_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = None;
                    state.thermostat_hysteresis_c = 1.5;
                }),
            ),
            (
                "non-finite demand-response duration",
                corrupt_boiler_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(f64::NAN);
                }),
            ),
            (
                "non-positive demand-response duration",
                corrupt_boiler_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(0.0);
                }),
            ),
        ];

        let registry = EquipmentRegistry::new();
        for (kind, cfg) in [
            ("Electric Boiler", eb_config(8_000.0, 1.0)),
            ("Gas Boiler", gb_config(10_000.0, 0.8)),
        ] {
            let mut target = registry.create(kind, cfg.clone()).unwrap();
            target.init(&cfg, &env).unwrap();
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
            step_boiler(target.as_mut(), &env, 30);
            let before_state = target.save_state().unwrap();
            let before_core = target.core_output().clone();
            let before_telemetry = target.telemetry().clone();
            let before_controller = target.hvac_controller();

            for (label, blob) in &corrupt {
                let err = target
                    .load_state(blob)
                    .expect_err(&format!("{kind}: {label} must be rejected"));
                assert!(
                    matches!(
                        err,
                        HaresError::ThermostatBand { .. }
                            | HaresError::Equipment(_)
                            | HaresError::Control(_)
                    ),
                    "{kind}: {label}: {err:?}"
                );
                assert_eq!(
                    target.save_state().unwrap(),
                    before_state,
                    "{kind}: {label}"
                );
                assert_eq!(*target.core_output(), before_core, "{kind}: {label}");
                assert_eq!(*target.telemetry(), before_telemetry, "{kind}: {label}");
                assert_eq!(
                    target.hvac_controller(),
                    before_controller,
                    "{kind}: {label}"
                );
            }
        }
    }

    #[test]
    fn boilers_reject_live_duct_sealing() {
        let environment = env(20.0);
        let cfg = eb_config(5_000.0, 1.0);
        let mut electric = ElectricBoiler::new(cfg.clone());
        electric.init(&cfg, &environment).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            &mut electric,
            "electric boiler",
        );

        let cfg = gb_config(5_000.0, 0.9);
        let mut gas = GasBoiler::new(cfg.clone());
        gas.init(&cfg, &environment).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(&mut gas, "gas boiler");
    }

    #[test]
    fn hvac_continuity_resets_boiler_local_state_and_keeps_configured_bounds() {
        use crate::hvac::ThermostatMode;

        let environment = env(18.0);
        macro_rules! check {
            ($label:literal, $cfg:expr, $new:expr, $seed:expr, $assert_extra:expr) => {{
                let cfg = $cfg;
                let mut donor = ($new)(cfg.clone());
                donor.init(&cfg, &environment).unwrap();
                donor
                    .apply_control(&ControlSignal::ThermalSetpoint {
                        heating_setpoint_c: Some(21.0),
                        cooling_setpoint_c: Some(26.0),
                        deadband_c: Some(1.0),
                    })
                    .unwrap_or_else(|err| panic!("{}: donor signal: {err}", $label));
                let donor_setpoints = donor.thermostat_setpoint_state();
                let state = donor
                    .capture_continuity_state()
                    .unwrap_or_else(|| panic!("{}: boiler captures continuity", $label));

                let mut replacement = ($new)(cfg.clone());
                replacement.init(&cfg, &environment).unwrap();
                replacement.hvac.thermostat_fsm.min_on_time_s = 120.0;
                replacement.hvac.thermostat_fsm.min_off_time_s = 180.0;
                replacement.hvac.thermostat_fsm.mode = ThermostatMode::Heating;
                replacement.hvac.runtime.duty_cycle = 0.8;
                replacement.hvac.runtime.ideal_capacity_request_w = Some(0.0);
                replacement.hvac.control.max_capacity_fraction = 0.3;
                replacement.operating_mode = OperatingMode::Heating;
                replacement.run_time_s = 600.0;
                replacement.use_ideal = true;
                replacement.mode_override = Some(OperatingMode::Off);
                replacement.dr_level = DRLevel::Critical;
                replacement.dr_duration_remaining_s = Some(120.0);
                replacement.fluid_payload_seen = true;
                replacement.telemetry.set(tk::ELECTRIC_KW, 2.5);
                replacement
                    .telemetry
                    .set(tk::OPERATING_MODE, OperatingMode::Heating.as_code());
                replacement.telemetry.set(tk::PART_LOAD_RATIO, 0.4);
                replacement.core_output.state.operating_mode = Some(OperatingMode::Heating);
                ($seed)(&mut replacement);

                replacement
                    .apply_continuity_state(&state)
                    .unwrap_or_else(|err| panic!("{}: continuity applies: {err}", $label));

                assert_eq!(
                    replacement.hvac.thermostat_fsm.mode,
                    ThermostatMode::Deadband,
                    "{}: thermostat mode resets",
                    $label
                );
                assert_eq!(
                    replacement.hvac.thermostat_fsm.min_on_time_s, 120.0,
                    "{}: configured min_on_time_s stays",
                    $label
                );
                assert_eq!(
                    replacement.hvac.thermostat_fsm.min_off_time_s, 180.0,
                    "{}: configured min_off_time_s stays",
                    $label
                );
                assert_eq!(
                    replacement.thermostat_setpoint_state(),
                    donor_setpoints,
                    "{}: thermostat setpoints transfer",
                    $label
                );
                assert_eq!(replacement.hvac.runtime.duty_cycle, 0.0, "{}", $label);
                assert!(
                    replacement.hvac.runtime.ideal_capacity_request_w.is_none(),
                    "{}",
                    $label
                );
                assert_eq!(
                    replacement.hvac.control.max_capacity_fraction, 1.0,
                    "{}",
                    $label
                );
                assert_eq!(replacement.operating_mode, OperatingMode::Off, "{}", $label);
                assert_eq!(replacement.run_time_s, 0.0, "{}", $label);
                assert!(!replacement.use_ideal, "{}", $label);
                assert_eq!(replacement.mode_override, None, "{}", $label);
                assert_eq!(replacement.dr_level, DRLevel::Normal, "{}", $label);
                assert_eq!(replacement.dr_duration_remaining_s, None, "{}", $label);
                assert!(!replacement.fluid_payload_seen, "{}", $label);
                assert_eq!(
                    replacement.core_output.state.operating_mode,
                    Some(OperatingMode::Off),
                    "{}: reset immediate mode publishes",
                    $label
                );
                assert_eq!(
                    replacement.core_output.state.setpoint_c,
                    Some(21.0),
                    "{}: reset immediate setpoint publishes",
                    $label
                );
                assert_eq!(
                    replacement.telemetry.get(tk::ELECTRIC_KW),
                    Some(0.0),
                    "{}: stale electric draw clears",
                    $label
                );
                assert_eq!(
                    replacement.telemetry.get(tk::OPERATING_MODE),
                    Some(OperatingMode::Off.as_code()),
                    "{}: reset mode telemetry publishes",
                    $label
                );
                assert_eq!(
                    replacement.telemetry.get(tk::PART_LOAD_RATIO),
                    Some(0.0),
                    "{}: part-load baseline publishes",
                    $label
                );
                assert_eq!(
                    replacement.telemetry.get(tk::HEATING_SETPOINT_C),
                    Some(21.0),
                    "{}: transferred setpoint telemetry publishes",
                    $label
                );
                ($assert_extra)(&replacement);
                hares_types::validate_core_contract(
                    replacement.descriptor(),
                    replacement.core_output(),
                    &mut Vec::new(),
                )
                .unwrap_or_else(|err| panic!("{}: core contract: {err}", $label));
            }};
        }
        check!(
            "Electric Boiler",
            eb_config(5_000.0, 1.0),
            ElectricBoiler::new,
            |replacement: &mut ElectricBoiler| {
                replacement.last_nominal_draw_w = Some(4_321.0);
            },
            |replacement: &ElectricBoiler| {
                assert_eq!(
                    replacement.last_nominal_draw_w, None,
                    "Electric Boiler: stale nominal draw resets"
                );
            }
        );
        check!(
            "Gas Boiler",
            gb_config(5_000.0, 0.9),
            GasBoiler::new,
            |_replacement: &mut GasBoiler| {},
            |_replacement: &GasBoiler| {}
        );
    }
}
