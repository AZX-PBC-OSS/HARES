//! Gas and electric furnace models.

use std::borrow::Cow;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentHealthCounts, EquipmentId, ExecutionStage, FuelPower, FuelType,
    HaresError, HvacControllerSnapshot, HvacControllerUpdate, OperatingMode, PortContribution,
    PortDeclaration, PortSlots, ResolvedHvacController, Telemetry, TelemetryField,
    TelemetrySlotCache, ThermalCategory, Warning,
};
use serde::{Deserialize, Serialize};

use hares_types::telemetry_keys as tk;

use crate::hvac::heating_config::{ElectricFurnaceConfig, GasFurnaceConfig};
use crate::{
    Equipment, EquipmentConfig, EquipmentRegistry, ThermostatSetpointState, load_versioned,
    try_save_versioned,
};

use super::{
    HvacEquipment, HvacEquipmentType, RuntimeSetpointOverride, ThermostatMode,
    core_config::require_typed_with_source_context,
    duct_distribution::{
        DuctDistributionInputs, DuctDistributionSnapshot, DuctSeason, DynamicDuctDelivery,
        DynamicDuctResolution, SimpleDynamicStep, directional_duct_loss_w,
        evaluate_dynamic_step_delivery, resolve_simple_heating_dynamic,
    },
    helpers::{
        HvacHelperTelemetryCaches, SimpleHeatingPreviewInputs, advance_simple_heating_dr_duration,
        apply_simple_heating_ideal_capacity_control, apply_simple_hvac_controller_update,
        apply_simple_mode_override_and_dr, apply_simple_mode_override_in_control,
        combustion_fuel_from_config, outage_forces_off, prepare_heating_control,
        prepare_simple_hvac_controller_update, preview_simple_heating_call,
        register_ebm_telemetry_keys, resolve_setpoints_for_control_shortcut, served_zone_ports,
        simple_heating_dynamic_ideal_capacity_has_delivery, simple_heating_forced_off,
        simple_heating_ideal_capacity_has_delivery, simple_heating_ideal_forced_off,
        simple_heating_mode_override_forces_heat, simple_heating_setpoint_state,
        simple_hvac_controller_snapshot, step_equivalent_battery, unavailable_period_forces_off,
        update_heating_control, validate_checkpointed_simple_heating_controller,
        write_ebm_telemetry,
    },
};
use crate::config::{constructor_equipment_id, constructor_zone_id};

/// Default gas furnace AFUE. DOE 10 CFR Part 430, federal minimum.
const DEFAULT_GAS_AFUE: f64 = 0.8;

pub struct ElectricFurnace {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    hvac: HvacEquipment,
    rated_capacity_w: f64,
    eir: f64,
    fan_power_w: f64,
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
    /// The class ZIP row for the resistance element (class default
    /// pf 1.0 → Q exactly zero, or a user `"zip"` override): its real
    /// polynomial scales the element's draw and delivered heat at the bus
    /// voltage through the recorded deep-sag form.
    zip: hares_physics::zip::ResolvedZip,
    /// The blower fan motor component's REACTIVE row (pf 0.87), derived
    /// at init via `hvac::reactive::secondary_motor_zip`: the reactive
    /// sum's surface, the unit-level pf = 0.0 sentinel included. The
    /// blower's REAL response never consults this row; it evaluates the
    /// physical `hvac::reactive::FAN_MOTOR_ZIP` row.
    fan_zip: hares_physics::zip::ZipLoad,
    /// Memos of `zip.pf` and `fan_zip.pf`'s tangents, refreshed when the
    /// owning rows are (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    fan_zip_pf_cache: hares_physics::zip::PowerFactorCache,
    /// The moment's nominal component draw of the most recent step (W, the
    /// element's and blower's pre-scaling sum at the reference voltage):
    /// the premise aggregate's weight for this unit, which un-scales the
    /// stepped draw through the assembled response it reports. `None` when
    /// the step drew nothing.
    last_nominal_draw_w: Option<f64>,
    telemetry_caches: FurnaceTelemetryCaches,
}

pub struct GasFurnace {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    hvac: HvacEquipment,
    rated_capacity_w: f64,
    fuel_efficiency: f64,
    fan_power_w: f64,
    fuel_type: FuelType,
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
    /// The class ZIP row: blower fan motor pf 0.87; the blower's draw
    /// evaluates the row's real polynomial at the bus voltage through the
    /// recorded deep-sag form; Q comes from ZipLoad::reactive_var.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    telemetry_caches: FurnaceTelemetryCaches,
}

/// Version 2: the thermostat hysteresis is persisted.
/// Version 3: the electric furnace's assembled base is persisted with the
/// moment draw it un-scales (the gas furnace stores `None`).
/// Version 4: the declared load fraction no longer scales the served surfaces
/// (the sequential allocator sets the served share), so a v3 blob's magnitudes
/// are not the values this build writes and are refused.
/// Version 5: the controller snapshot and finite demand-response duration
/// persist alongside the runtime event band.
/// Version 6: the postcard-safe duct-distribution snapshot persists the live
/// duct configuration and resolved distribution; a v5 blob is refused.
const FURNACE_CHECKPOINT_VERSION: u32 = 6;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FurnaceState {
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
    /// The moment's assembled base (the element's and blower's pre-scaling
    /// draw), the pair to `electric_w`.
    last_nominal_draw_w: Option<f64>,
    thermal_output_w: f64,
    fuel_input_w: f64,
    speed_index: f64,
    runtime_fraction: f64,
    main_power_w: f64,
    duct_loss_w: f64,
    mode_override: Option<OperatingMode>,
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
    duct: Option<DuctDistributionSnapshot>,
}

/// Slot caches for the furnace hot-loop telemetry writes and the shared HVAC
/// helper channels, so a steady-state step resolves each dense slot without
/// hashing its key. A schema change (re-init or restore) refreshes a cache in
/// place. Electric and gas furnaces share the struct: each instance owns its
/// own caches.
#[derive(Debug, Default)]
struct FurnaceTelemetryCaches {
    fan_kw: TelemetrySlotCache,
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    thermal_output_w: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
    supply_air_temp_c: TelemetrySlotCache,
    heating_setpoint_c: TelemetrySlotCache,
    cooling_setpoint_c: TelemetrySlotCache,
    schedule_heating_setpoint_c: TelemetrySlotCache,
    schedule_cooling_setpoint_c: TelemetrySlotCache,
    runtime_heating_setpoint_c: TelemetrySlotCache,
    runtime_cooling_setpoint_c: TelemetrySlotCache,
    runtime_fraction: TelemetrySlotCache,
    main_power_kw: TelemetrySlotCache,
    duct_loss_w: TelemetrySlotCache,
    duct_infiltration_w: TelemetrySlotCache,
    speed_index: TelemetrySlotCache,
    speed_frac: TelemetrySlotCache,
    part_load_ratio: TelemetrySlotCache,
    part_load_factor: TelemetrySlotCache,
    startup_multiplier: TelemetrySlotCache,
    duty_cycle: TelemetrySlotCache,
    time_at_current_speed_s: TelemetrySlotCache,
    mode_duration_s: TelemetrySlotCache,
    helpers: HvacHelperTelemetryCaches,
}

impl ElectricFurnace {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed("Electric Furnace"),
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
            telemetry_fields: electric_furnace_telemetry_fields(),
            zone_type: None,
        };

        Self {
            descriptor,
            ports: served_zone_ports(&[PortDeclaration::electrical()], zone, false),
            telemetry: electric_furnace_default_telemetry(),
            core_output: CoreOutput::default(),
            hvac: HvacEquipment::new(HvacEquipmentType::ElectricFurnace, zone),
            rated_capacity_w: 0.0,
            eir: 1.0,
            fan_power_w: 0.0,
            operating_mode: OperatingMode::Off,
            run_time_s: 0.0,
            use_ideal: false,
            mode_override: None,
            dr_level: DRLevel::Normal,
            dr_duration_remaining_s: None,
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            fan_zip: hares_physics::zip::ZipLoad::constant_power(),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            fan_zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            last_nominal_draw_w: None,
            telemetry_caches: FurnaceTelemetryCaches::default(),
        }
    }

    fn served_full_on_sensible_w(&self, env: &EnvironmentState) -> f64 {
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let element_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        let fan_multiplier = super::reactive::secondary_motor_real_multiplier(
            &super::reactive::FAN_MOTOR_ZIP,
            bus_voltage_pu,
        );
        BusAvailability::of(&env.grid, self.electrical_bus_id())
            .served(self.rated_capacity_w * element_multiplier + self.fan_power_w * fan_multiplier)
    }
}

impl Equipment for ElectricFurnace {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        Some(self.hvac.config.design_airflow_m3_s)
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.hvac.config.design_airflow_m3_s = airflow_m3_s;
        let rated_airflow_m3_s = self.rated_capacity_w * self.hvac.config.airflow_m3_s_per_w;
        self.fan_power_w = self.hvac.fan_power_w(rated_airflow_m3_s);
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        Some(self.hvac.shared_airflow_info())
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

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.hvac.set_duct_step_context(ctx);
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
        FURNACE_CHECKPOINT_VERSION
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
            require_typed_with_source_context::<ElectricFurnaceConfig>(config, "Electric Furnace")?;
        typed.validate()?;
        self.hvac.init(config, env)?;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        // The blower's reactive row takes the `secondary_pf.fan` override
        // (only `pf` changes); its real response keeps evaluating the
        // physical `FAN_MOTOR_ZIP` row.
        self.fan_zip = super::reactive::secondary_motor_zip(
            &self.zip,
            super::reactive::secondary_motor_zip_with_pf(
                super::reactive::FAN_MOTOR_ZIP,
                typed.secondary_pf.and_then(|pf| pf.fan),
            ),
        );
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.fan_zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.fan_zip.pf);
        self.rated_capacity_w = typed.capacity_w.max(0.0);
        self.eir = typed.eir;
        let airflow_m3_s = self.hvac.config.airflow_m3_s_per_w * self.rated_capacity_w;
        self.hvac.config.configured_design_airflow_m3_s = typed.design_airflow_m3_s;
        self.hvac.config.own_max_airflow_m3_s = airflow_m3_s;
        self.hvac.config.design_airflow_m3_s = super::core_config::resolve_design_airflow_m3_s(
            config.name.as_str(),
            typed.design_airflow_m3_s,
            airflow_m3_s,
        )?;
        // The SI specific fan power wins over the absolute `fan_power_w`.
        // The single-stage unit's maximum primary-stage airflow is its rated
        // airflow; normalize an absolute-only declaration there so the shared
        // design point follows the same cubic law.
        if typed.fan_power_w_per_m3_s.is_none()
            && let Some(fan_power_w) = typed.fan_power_w
        {
            self.hvac.config.fan_power_w_per_m3_s = if airflow_m3_s > 0.0 {
                fan_power_w.max(0.0) / airflow_m3_s
            } else {
                0.0
            };
        }
        self.fan_power_w = self.hvac.fan_power_w(airflow_m3_s);
        typed.ducts.validate("Electric Furnace")?;
        self.hvac.init_duct_distribution(
            &typed.ducts,
            &DuctDistributionInputs {
                season: DuctSeason::Heating,
                capacity_w: self.rated_capacity_w,
                fan_flow_m3_s: airflow_m3_s,
                n_speeds: typed.number_of_speeds.max(1),
                capacity_low_w: None,
                fan_flow_low_m3_s: None,
                is_heat_pump: false,
            },
        )?;
        let needs_humidity = self.hvac.dynamic_ducts_active();
        self.hvac
            .rebuild_thermal_ports(&mut self.ports, needs_humidity);
        self.descriptor.zone = self.hvac.config.zone_id;
        self.hvac.config.heating_capacities_w = vec![self.rated_capacity_w];
        self.hvac.config.eir_by_stage = vec![self.eir];
        self.hvac.runtime.startup.c_d = 0.0;
        self.operating_mode = OperatingMode::Off;
        self.run_time_s = 0.0;
        self.telemetry = electric_furnace_default_telemetry();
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
            "Electric Furnace",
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
        let ideal_capacity_request_w = self.hvac.runtime.ideal_capacity_request_w.take();
        let ideal_capacity_signal_arrived = ideal_capacity_request_w.is_some();
        let control_forced_off = std::mem::take(&mut self.hvac.control_forced_off);
        if let Some(err) = self.hvac.take_control_error() {
            return Err(err);
        }
        let ideal_capacity_w = ideal_capacity_request_w.unwrap_or(0.0);
        let mut duty = self.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
        let dynamic_resolution = if self.hvac.dynamic_ducts_active() {
            Some(self.hvac.resolve_dynamic_duct(env)?)
        } else {
            None
        };
        let dynamic_requested = dynamic_resolution.is_some()
            && self.use_ideal
            && ideal_capacity_signal_arrived
            && !control_forced_off;
        if dynamic_requested {
            if ideal_capacity_w <= f64::EPSILON {
                if !simple_heating_mode_override_forces_heat(self.mode_override) {
                    duty = 0.0;
                }
            } else if let Some(resolution) = dynamic_resolution.as_ref() {
                let full_on_sensible_w = self.rated_capacity_w + self.fan_power_w;
                match resolve_simple_heating_dynamic(
                    resolution,
                    full_on_sensible_w,
                    ideal_capacity_w,
                )? {
                    SimpleDynamicStep::Dynamic { plr, delivery } => {
                        duty = if delivery.held_off { 0.0 } else { plr };
                    }
                    SimpleDynamicStep::StaticFallback { served_fraction } => {
                        duty = if served_fraction > 0.0 && full_on_sensible_w > 0.0 {
                            (ideal_capacity_w / served_fraction / full_on_sensible_w)
                                .clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                    }
                }
            }
            self.hvac.runtime.duty_cycle = duty;
        }
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the resistive element's draw and its delivered
        // heat evaluate the unit row's real polynomial at the ACTUAL bus
        // voltage (the impedance share, P = V²/R, the row's declared
        // shares honored); the blower motor evaluates its own fan-motor
        // row, and its waste heat follows its scaled draw. The control
        // composition (duty) acts on the rated draw; the voltage response
        // multiplies the result (the two multiplications commute). The
        // declared load fraction no longer scales the served surface; the
        // sequential allocator sets the control request and a zero fraction
        // is held in `Standby` by the control pass.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let element_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        // The blower's real response evaluates the physical fan-motor row
        // (the sentinel or not: pf = 0.0 is reactive-only and must never
        // flatten it); the sentinel-substituted `fan_zip` row is the
        // reactive sum's surface only.
        let fan_multiplier = super::reactive::secondary_motor_real_multiplier(
            &super::reactive::FAN_MOTOR_ZIP,
            bus_voltage_pu,
        );
        // The moment's nominal component draw: the element's and blower's
        // pre-scaling sum, the composition the scaled draws below evaluate
        // through their own rows. The premise aggregate weights this unit
        // by it and answers the assembled response, the scaled sum over it.
        let nominal_component_w = self.rated_capacity_w * duty * self.eir + self.fan_power_w * duty;
        let mut last_nominal_draw_w = (nominal_component_w > 0.0).then_some(nominal_component_w);
        let mut gross_capacity_w = self.rated_capacity_w * duty * element_multiplier;
        let mut fan_w = (self.fan_power_w * duty) * fan_multiplier;
        // Heating element power + fan power
        let element_w = gross_capacity_w * self.eir;
        let mut electric_w = element_w + fan_w;

        // Per-component reactive (see `hvac::reactive`): the resistance
        // element at the unit ZIP (pf 1.0 → Q ≡ 0), the blower fan motor at
        // pf 0.87.
        let mut reactive_power_var =
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, element_w, bus_voltage_pu)
                + self
                    .fan_zip
                    .reactive_var_cached(&self.fan_zip_pf_cache, fan_w, bus_voltage_pu);
        // Fan waste heat contributes to zone sensible gain (OCHRE HVAC.py line 543).
        let fan_heat_w = fan_w;
        let mut total_sensible_w = gross_capacity_w + fan_heat_w;
        let dse = self.hvac.effective_duct_dse();
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the element and blower draw and deliver
        // heat for the energized fraction.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(electric_w);
        gross_capacity_w = availability.served(gross_capacity_w);
        fan_w = availability.served(fan_w);
        electric_w = availability.served(electric_w);
        reactive_power_var = availability.served(reactive_power_var);
        total_sensible_w = availability.served(total_sensible_w);
        let mut dynamic_delivery = match &dynamic_resolution {
            Some(DynamicDuctResolution::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            }) => Some(DynamicDuctDelivery {
                served_sensible_w: total_sensible_w * served_fraction,
                served_latent_w: 0.0,
                duct_zone_sensible_w: total_sensible_w * duct_loss_fraction,
                duct_zone_latent_w: 0.0,
                infiltration_sensible_w: 0.0,
                duct_loss_w: directional_duct_loss_w(total_sensible_w * (1.0 - served_fraction)),
                held_off: false,
            }),
            Some(resolution) => {
                if duty <= 0.0 || total_sensible_w <= 0.0 {
                    Some(DynamicDuctDelivery {
                        held_off: true,
                        ..DynamicDuctDelivery::default()
                    })
                } else {
                    evaluate_dynamic_step_delivery(
                        resolution,
                        duty,
                        availability.fraction(),
                        total_sensible_w,
                        0.0,
                    )?
                }
            }
            None => None,
        };
        if dynamic_delivery
            .as_ref()
            .is_some_and(|delivery| delivery.held_off)
        {
            gross_capacity_w = 0.0;
            fan_w = 0.0;
            electric_w = 0.0;
            reactive_power_var = 0.0;
            total_sensible_w = 0.0;
            dynamic_delivery = Some(DynamicDuctDelivery {
                held_off: true,
                ..DynamicDuctDelivery::default()
            });
            self.hvac.runtime.duty_cycle = 0.0;
            last_nominal_draw_w = None;
            self.operating_mode = OperatingMode::Off;
        }
        let thermal_output_w = match &dynamic_delivery {
            Some(delivery) => delivery.served_sensible_w + delivery.served_latent_w,
            None => total_sensible_w * dse,
        };
        let ebm_window = step_equivalent_battery(&self.hvac, env)?;

        if electric_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (electric_w),
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }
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
        } else if total_sensible_w > 0.0 {
            self.hvac.write_zone_thermal_contributions(
                ports,
                total_sensible_w,
                0.0,
                ThermalCategory::HvacHeating,
            )?;
        }

        if self.operating_mode == OperatingMode::Heating && duty > 0.0 {
            self.run_time_s += dt.as_secs_f64();
        }

        let duct_loss_w = match &dynamic_delivery {
            Some(delivery) => delivery.duct_loss_w,
            None => gross_capacity_w * (1.0 - dse),
        };
        let duct_infiltration_w = dynamic_delivery
            .as_ref()
            .map_or(0.0, |delivery| delivery.infiltration_sensible_w);
        // OCHRE HVAC.py:575: main_power = total_input - fan.
        // Electric furnace: main = heating elements = electric_w - fan_w.
        let main_power_w = (electric_w - fan_w).max(0.0);
        let has_nonzero_flow = electric_w > 0.0 || thermal_output_w != 0.0;
        self.operating_mode = self
            .operating_mode
            .resolve_idle(has_nonzero_flow, Some(thermal_output_w));
        let rtf = if self.operating_mode != OperatingMode::Off {
            self.hvac.runtime.duty_cycle.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let sp = self.hvac.effective_setpoints();
        self.telemetry
            .set_existing_cached(&mut self.telemetry_caches.fan_kw, tk::FAN_KW, fan_w);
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
            &mut self.telemetry_caches.thermal_output_w,
            tk::THERMAL_OUTPUT_W,
            thermal_output_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.operating_mode.as_code(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.supply_air_temp_c,
            tk::SUPPLY_AIR_TEMP_C,
            self.hvac.config.supply_air_temp_c,
        );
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
            &mut self.telemetry_caches.runtime_fraction,
            tk::RUNTIME_FRACTION,
            rtf,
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
            &mut self.telemetry_caches.speed_index,
            tk::SPEED_INDEX,
            self.hvac.runtime.last_speed_index as f64,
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
            performance: CorePerformance {
                cop: None,
                main_power_w: Some(main_power_w),
            },
        };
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
            cross_tier_deadband_events: self.hvac.take_cross_tier_deadband_count(),
            ..Default::default()
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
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
                fsm.effective_setpoints().heating_c
            },
        )
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &FurnaceState {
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
                thermal_output_w: self.telemetry.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                fuel_input_w: 0.0,
                speed_index: self.telemetry.get(tk::SPEED_INDEX).unwrap_or(0.0),
                runtime_fraction: self.telemetry.get(tk::RUNTIME_FRACTION).unwrap_or(0.0),
                main_power_w: self.telemetry.get(tk::MAIN_POWER_KW).unwrap_or(0.0),
                duct_loss_w: self.telemetry.get(tk::DUCT_LOSS_W).unwrap_or(0.0),
                mode_override: self.mode_override,
                dr_level: self.dr_level,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                duct: self.hvac.duct_checkpoint_snapshot(),
            },
            Self::checkpoint_version(),
            "ElectricFurnace",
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
            "ElectricFurnace",
            self.descriptor().id,
            |snap| {
                let force_ideal_capacity =
                    snap.extra_bool("ElectricFurnace", self.descriptor().id)?;
                self.load_state(&snap.checkpoint)?;
                self.hvac.force_ideal_capacity = force_ideal_capacity;
                self.telemetry.clone_from(&snap.telemetry);
                self.core_output.clone_from(&snap.core_output);
                Ok(())
            },
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: FurnaceState = load_versioned(
            state,
            Self::checkpoint_version(),
            "ElectricFurnace",
            self.descriptor().id,
        )?;
        let (duct, duct_modified) = match decoded.duct {
            Some(snapshot) => (self.hvac.validate_duct_snapshot(snapshot)?, true),
            None => (self.hvac.validate_initial_duct_snapshot()?, false),
        };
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
        // The furnace checkpoint predates the separate mode-start field the
        // cooling and heat-pump checkpoints carry. Every mode change goes
        // through `set_mode`, which records the same instant in both fields,
        // so restoring the start from the persisted switch keeps the resumed
        // telemetry and minimum-cycle checks aligned with a continuous run.
        self.hvac.thermostat_fsm.mode_start_at = decoded.last_mode_switch_at;
        self.hvac.thermostat_fsm.runtime_setpoints = decoded.runtime_setpoints;
        self.operating_mode = decoded.operating_mode;
        self.run_time_s = decoded.run_time_s;
        self.mode_override = decoded.mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        // Transient control state is not checkpointed: a restored unit must
        // resolve its own current-step schedules without retaining the
        // replaced run's preparation marker or parked error.
        self.hvac.clear_control_preparation();
        self.hvac.clear_duct_step_context();
        // `set_mode` records both timestamps together, so the persisted
        // switch time also restores the min-on/min-off clock's start.
        self.hvac.thermostat_fsm.mode_start_at = decoded.last_mode_switch_at;
        let _ = self.hvac.take_control_error();
        self.hvac.runtime.ideal_capacity_request_w = None;
        self.hvac.control_forced_off = false;
        if duct_modified {
            self.hvac.commit_duct_snapshot(duct);
        } else {
            self.hvac.commit_initial_duct_snapshot(duct);
        }
        let needs_humidity = self.hvac.dynamic_ducts_active();
        self.hvac
            .rebuild_thermal_ports(&mut self.ports, needs_humidity);
        // The moment's assembled base restores with the draw it un-scales;
        // a non-finite or non-positive report is no base.
        self.last_nominal_draw_w = decoded
            .last_nominal_draw_w
            .filter(|nominal_w| nominal_w.is_finite() && *nominal_w > 0.0);
        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry
            .insert(tk::THERMAL_OUTPUT_W, decoded.thermal_output_w);
        self.telemetry
            .insert(tk::OPERATING_MODE, decoded.operating_mode.as_code());
        self.telemetry
            .insert(tk::SUPPLY_AIR_TEMP_C, self.hvac.config.supply_air_temp_c);
        self.telemetry.insert(tk::SPEED_INDEX, decoded.speed_index);
        self.telemetry
            .insert(tk::RUNTIME_FRACTION, decoded.runtime_fraction);
        self.telemetry
            .insert(tk::MAIN_POWER_KW, decoded.main_power_w);
        self.telemetry.insert(tk::DUCT_LOSS_W, decoded.duct_loss_w);
        self.telemetry.insert(tk::DUCT_INFILTRATION_W, 0.0);
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal: the flows from the
        // checkpointed `electric_w`/`thermal_output_w`, the mode from the
        // checkpointed `operating_mode` (the pair the step published was
        // guard-valid), the setpoint from the restored thermostat state.
        // The reactive ZIP power is not checkpointed and publishes as 0.
        // `CoreOutput::default()` (all fields `None`) violates the
        // presence rules for every declared capability
        // (ELECTRIC/REACTIVE/HAS_MODE/THERMAL/HAS_SETPOINT) — the restore
        // contract is that a checkpoint restores a state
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
            performance: CorePerformance {
                cop: None,
                main_power_w: Some(decoded.main_power_w),
            },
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
            "Electric Furnace",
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
            SimpleHeatingPreviewInputs {
                fan_power_w: self.fan_power_w,
                served_full_on_sensible_w: self.served_full_on_sensible_w(env),
            },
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
        if forced_off {
            return false;
        }
        if self.hvac.dynamic_ducts_active() {
            return self.use_ideal
                && simple_heating_dynamic_ideal_capacity_has_delivery(
                    &self.hvac,
                    env,
                    self.rated_capacity_w,
                    self.fan_power_w,
                    self.served_full_on_sensible_w(env),
                    solved_capacity_w,
                    BusAvailability::of(&env.grid, self.electrical_bus_id()).fraction(),
                    self.mode_override,
                );
        }
        simple_heating_ideal_capacity_has_delivery(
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

impl GasFurnace {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        let fuel_type = combustion_fuel_from_config(&config);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed("Gas Furnace"),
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
                | CoreCapabilities::HAS_SPEED
                | CoreCapabilities::HAS_SETPOINT,
            telemetry_fields: gas_furnace_telemetry_fields(),
            zone_type: None,
        };

        Self {
            descriptor,
            ports: served_zone_ports(
                &[PortDeclaration::fuel(), PortDeclaration::electrical()],
                zone,
                false,
            ),
            telemetry: gas_furnace_default_telemetry(),
            core_output: CoreOutput::default(),
            hvac: HvacEquipment::new(HvacEquipmentType::GasFurnace, zone),
            rated_capacity_w: 0.0,
            fuel_efficiency: DEFAULT_GAS_AFUE,
            fan_power_w: 0.0,
            fuel_type,
            operating_mode: OperatingMode::Off,
            run_time_s: 0.0,
            use_ideal: false,
            mode_override: None,
            dr_level: DRLevel::Normal,
            dr_duration_remaining_s: None,
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            telemetry_caches: FurnaceTelemetryCaches::default(),
        }
    }

    fn served_full_on_sensible_w(&self, env: &EnvironmentState) -> f64 {
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let fan_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        BusAvailability::of(&env.grid, self.electrical_bus_id())
            .served(self.rated_capacity_w + self.fan_power_w * fan_multiplier)
    }
}

impl Equipment for GasFurnace {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        Some(self.hvac.config.design_airflow_m3_s)
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.hvac.config.design_airflow_m3_s = airflow_m3_s;
        let rated_airflow_m3_s = self.rated_capacity_w * self.hvac.config.airflow_m3_s_per_w;
        self.fan_power_w = self.hvac.fan_power_w(rated_airflow_m3_s);
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        Some(self.hvac.shared_airflow_info())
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

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.hvac.set_duct_step_context(ctx);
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
        FURNACE_CHECKPOINT_VERSION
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
        let typed = require_typed_with_source_context::<GasFurnaceConfig>(config, "Gas Furnace")?;
        typed.validate()?;
        self.hvac.init(config, env)?;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.rated_capacity_w = typed.capacity_w.max(0.0);
        self.fuel_efficiency = typed.afue;
        self.fuel_type = typed.fuel_type;
        self.descriptor.fuel = self.fuel_type;
        let rated_airflow_m3_s = self.rated_capacity_w * self.hvac.config.airflow_m3_s_per_w;
        let own_max_capacity_w = typed
            .stage_heating_capacities_w
            .as_deref()
            .unwrap_or_default()
            .iter()
            .copied()
            .fold(self.rated_capacity_w, f64::max);
        let own_max_airflow_m3_s = own_max_capacity_w * self.hvac.config.airflow_m3_s_per_w;
        self.hvac.config.configured_design_airflow_m3_s = typed.design_airflow_m3_s;
        self.hvac.config.own_max_airflow_m3_s = own_max_airflow_m3_s;
        self.hvac.config.design_airflow_m3_s = super::core_config::resolve_design_airflow_m3_s(
            config.name.as_str(),
            typed.design_airflow_m3_s,
            own_max_airflow_m3_s,
        )?;
        // The SI specific fan power wins over the absolute `fan_power_w`.
        // Normalize an absolute-only declaration at the unit's own
        // maximum primary-stage airflow so the shared design point follows
        // the same cubic law.
        if typed.fan_power_w_per_m3_s.is_none()
            && let Some(fan_power_w) = typed.fan_power_w
        {
            self.hvac.config.fan_power_w_per_m3_s = if own_max_airflow_m3_s > 0.0 {
                fan_power_w.max(0.0) / own_max_airflow_m3_s
            } else {
                0.0
            };
        }
        self.fan_power_w = self.hvac.fan_power_w(rated_airflow_m3_s);
        self.hvac.config.heating_capacities_w =
            if let Some(stages) = &typed.stage_heating_capacities_w {
                stages.clone()
            } else {
                vec![self.rated_capacity_w]
            };
        let default_eir = 1.0 / self.fuel_efficiency;
        let stage_count = self.hvac.config.heating_capacities_w.len();
        self.hvac.config.eir_by_stage = if let Some(stages) = &typed.stage_heating_eirs {
            stages.clone()
        } else {
            vec![default_eir; stage_count]
        };
        if self.hvac.config.heating_capacities_w.len() != self.hvac.config.eir_by_stage.len() {
            return Err(HaresError::Equipment(
                "heating capacity and EIR stage counts must match".to_string(),
            ));
        }
        let n_speeds = (usize::from(typed.number_of_speeds))
            .max(stage_count)
            .min(255) as u8;
        let capacity_low_w = (n_speeds > 1)
            .then(|| self.hvac.config.heating_capacities_w.first().copied())
            .flatten();
        let fan_flow_low_m3_s =
            capacity_low_w.map(|capacity_w| capacity_w * self.hvac.config.airflow_m3_s_per_w);
        self.hvac.init_duct_distribution(
            &typed.ducts,
            &DuctDistributionInputs {
                season: DuctSeason::Heating,
                capacity_w: self.rated_capacity_w,
                fan_flow_m3_s: rated_airflow_m3_s,
                n_speeds,
                capacity_low_w,
                fan_flow_low_m3_s,
                is_heat_pump: false,
            },
        )?;
        let needs_humidity = self.hvac.dynamic_ducts_active();
        self.hvac
            .rebuild_thermal_ports(&mut self.ports, needs_humidity);
        self.descriptor.zone = self.hvac.config.zone_id;
        self.hvac.runtime.startup.c_d = 0.0;
        self.operating_mode = OperatingMode::Off;
        self.run_time_s = 0.0;
        self.telemetry = gas_furnace_default_telemetry();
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
            "Gas Furnace",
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
        let ideal_capacity_request_w = self.hvac.runtime.ideal_capacity_request_w.take();
        let ideal_capacity_signal_arrived = ideal_capacity_request_w.is_some();
        let control_forced_off = std::mem::take(&mut self.hvac.control_forced_off);
        if let Some(err) = self.hvac.take_control_error() {
            return Err(err);
        }
        let ideal_capacity_w = ideal_capacity_request_w.unwrap_or(0.0);
        let mut duty = self.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
        let dynamic_resolution = if self.hvac.dynamic_ducts_active() {
            Some(self.hvac.resolve_dynamic_duct(env)?)
        } else {
            None
        };
        let dynamic_requested = dynamic_resolution.is_some()
            && self.use_ideal
            && ideal_capacity_signal_arrived
            && !control_forced_off;
        if dynamic_requested {
            if ideal_capacity_w <= f64::EPSILON {
                if !simple_heating_mode_override_forces_heat(self.mode_override) {
                    duty = 0.0;
                }
            } else if let Some(resolution) = dynamic_resolution.as_ref() {
                let full_on_sensible_w = self.rated_capacity_w + self.fan_power_w;
                match resolve_simple_heating_dynamic(
                    resolution,
                    full_on_sensible_w,
                    ideal_capacity_w,
                )? {
                    SimpleDynamicStep::Dynamic { plr, delivery } => {
                        duty = if delivery.held_off { 0.0 } else { plr };
                    }
                    SimpleDynamicStep::StaticFallback { served_fraction } => {
                        duty = if served_fraction > 0.0 && full_on_sensible_w > 0.0 {
                            (ideal_capacity_w / served_fraction / full_on_sensible_w)
                                .clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                    }
                }
            }
            self.hvac.runtime.duty_cycle = duty;
        }
        // Fuel is computed from gross capacity: the furnace burns fuel regardless
        // of duct losses. zone_heat_fractions distributes gross output by DSE.
        // The declared load fraction no longer scales the served surface; the
        // sequential allocator sets the control request and a zero fraction
        // is held in `Standby` by the control pass.
        let mut gross_capacity_w = self.rated_capacity_w * duty;
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the blower motor's draw evaluates the unit row
        // (the fan-motor row) at the ACTUAL bus voltage, and its waste
        // heat follows the scaled draw. The fuel-side heat is voltage
        // invariant. The control composition (duty) acts on the rated
        // draw; the voltage response multiplies the result.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let fan_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        let mut fan_w = (self.fan_power_w * duty) * fan_multiplier;
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step. The burner controls and blower are
        // electric, so fuel, delivered heat, and fan power all run for that
        // fraction, matching the dead-bus force-off contract.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(fan_w);
        fan_w = availability.served(fan_w);
        gross_capacity_w = availability.served(gross_capacity_w);
        let mut fuel_input_w = if gross_capacity_w > 0.0 {
            gross_capacity_w / self.fuel_efficiency
        } else {
            0.0
        };
        let mut reactive_power_var =
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, fan_w, bus_voltage_pu);
        // Fan waste heat contributes to zone sensible gain (OCHRE HVAC.py line 543).
        let fan_heat_w = fan_w;
        let mut total_sensible_w = gross_capacity_w + fan_heat_w;
        // Telemetry reports delivered capacity (post-DSE) for the conditioned zone.
        let dse = self.hvac.effective_duct_dse();
        let mut dynamic_delivery = match &dynamic_resolution {
            Some(DynamicDuctResolution::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            }) => Some(DynamicDuctDelivery {
                served_sensible_w: total_sensible_w * served_fraction,
                served_latent_w: 0.0,
                duct_zone_sensible_w: total_sensible_w * duct_loss_fraction,
                duct_zone_latent_w: 0.0,
                infiltration_sensible_w: 0.0,
                duct_loss_w: directional_duct_loss_w(total_sensible_w * (1.0 - served_fraction)),
                held_off: false,
            }),
            Some(resolution) => {
                if duty <= 0.0 || total_sensible_w <= 0.0 {
                    Some(DynamicDuctDelivery {
                        held_off: true,
                        ..DynamicDuctDelivery::default()
                    })
                } else {
                    evaluate_dynamic_step_delivery(
                        resolution,
                        duty,
                        availability.fraction(),
                        total_sensible_w,
                        0.0,
                    )?
                }
            }
            None => None,
        };
        if dynamic_delivery
            .as_ref()
            .is_some_and(|delivery| delivery.held_off)
        {
            gross_capacity_w = 0.0;
            fan_w = 0.0;
            fuel_input_w = 0.0;
            reactive_power_var = 0.0;
            total_sensible_w = 0.0;
            dynamic_delivery = Some(DynamicDuctDelivery {
                held_off: true,
                ..DynamicDuctDelivery::default()
            });
            self.hvac.runtime.duty_cycle = 0.0;
            self.operating_mode = OperatingMode::Off;
        }
        let thermal_output_w = match &dynamic_delivery {
            Some(delivery) => delivery.served_sensible_w + delivery.served_latent_w,
            None => total_sensible_w * dse,
        };
        let ebm_window = step_equivalent_battery(&self.hvac, env)?;

        if fuel_input_w > 0.0 {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type: self.fuel_type,
                consumption_w: fuel_input_w,
            })?;
        }
        if fan_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (fan_w),
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }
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
        } else if total_sensible_w > 0.0 {
            self.hvac.write_zone_thermal_contributions(
                ports,
                total_sensible_w,
                0.0,
                ThermalCategory::HvacHeating,
            )?;
        }

        if self.operating_mode == OperatingMode::Heating && duty > 0.0 {
            self.run_time_s += dt.as_secs_f64();
        }

        let duct_loss_w = match &dynamic_delivery {
            Some(delivery) => delivery.duct_loss_w,
            None => gross_capacity_w * (1.0 - dse),
        };
        let duct_infiltration_w = dynamic_delivery
            .as_ref()
            .map_or(0.0, |delivery| delivery.infiltration_sensible_w);
        // OCHRE HVAC.py:575: main_power = total_input_w - fan_w.
        // Gas furnace: main = gas input converted to kW. Fan is separate (electric).
        // OCHRE uses gas_therms_per_hour / kwh_to_therms; HARES uses fuel_input_w / 1000.
        let main_power_w = fuel_input_w;
        let has_nonzero_flow = fan_w > 0.0 || fuel_input_w > 0.0 || thermal_output_w != 0.0;
        self.operating_mode = self
            .operating_mode
            .resolve_idle(has_nonzero_flow, Some(thermal_output_w));
        let rtf = if self.operating_mode != OperatingMode::Off {
            self.hvac.runtime.duty_cycle.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let sp = self.hvac.effective_setpoints();
        self.telemetry
            .set_existing_cached(&mut self.telemetry_caches.fan_kw, tk::FAN_KW, fan_w);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            fan_w,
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
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.operating_mode.as_code(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.supply_air_temp_c,
            tk::SUPPLY_AIR_TEMP_C,
            self.hvac.config.supply_air_temp_c,
        );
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
            &mut self.telemetry_caches.speed_index,
            tk::SPEED_INDEX,
            self.hvac.runtime.last_speed_index as f64,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_fraction,
            tk::RUNTIME_FRACTION,
            rtf,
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
        let active_setpoint_c = sp.heating_c;
        write_ebm_telemetry(
            ebm_window,
            thermal_output_w,
            &mut self.telemetry,
            &mut self.telemetry_caches.helpers,
        )?;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(fan_w.max(0.0))),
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
                speed_index: Some(self.hvac.runtime.last_speed_index as u8),
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance {
                cop: None,
                main_power_w: Some(main_power_w),
            },
        };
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
            cross_tier_deadband_events: self.hvac.take_cross_tier_deadband_count(),
            ..Default::default()
        }
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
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
                fsm.effective_setpoints().heating_c
            },
        )
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &FurnaceState {
                mode: self.hvac.thermostat_fsm.mode,
                duty_cycle: self.hvac.runtime.duty_cycle,
                last_mode_switch_at: self.hvac.thermostat_fsm.last_mode_switch_at,
                runtime_setpoints: self.hvac.thermostat_fsm.runtime_setpoints,
                thermostat_hysteresis_c: self.hvac.thermostat_fsm.thermostat.hysteresis_c,
                controller: simple_hvac_controller_snapshot(&self.hvac),
                operating_mode: self.operating_mode,
                run_time_s: self.run_time_s,
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                // The gas furnace's electric draw is its blower alone (a
                // single row): no assembled base is needed.
                last_nominal_draw_w: None,
                thermal_output_w: self.telemetry.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                fuel_input_w: self.telemetry.get(tk::FUEL_INPUT_W).unwrap_or(0.0),
                speed_index: self.telemetry.get(tk::SPEED_INDEX).unwrap_or(0.0),
                runtime_fraction: self.telemetry.get(tk::RUNTIME_FRACTION).unwrap_or(0.0),
                main_power_w: self.telemetry.get(tk::MAIN_POWER_KW).unwrap_or(0.0),
                duct_loss_w: self.telemetry.get(tk::DUCT_LOSS_W).unwrap_or(0.0),
                mode_override: self.mode_override,
                dr_level: self.dr_level,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                duct: self.hvac.duct_checkpoint_snapshot(),
            },
            Self::checkpoint_version(),
            "GasFurnace",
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
        crate::serial::rollback_core_snapshot(state, "GasFurnace", self.descriptor().id, |snap| {
            let force_ideal_capacity = snap.extra_bool("GasFurnace", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.hvac.force_ideal_capacity = force_ideal_capacity;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: FurnaceState = load_versioned(
            state,
            Self::checkpoint_version(),
            "GasFurnace",
            self.descriptor().id,
        )?;
        let (duct, duct_modified) = match decoded.duct {
            Some(snapshot) => (self.hvac.validate_duct_snapshot(snapshot)?, true),
            None => (self.hvac.validate_initial_duct_snapshot()?, false),
        };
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
        // The furnace checkpoint predates the separate mode-start field the
        // cooling and heat-pump checkpoints carry. Every mode change goes
        // through `set_mode`, which records the same instant in both fields,
        // so restoring the start from the persisted switch keeps the resumed
        // telemetry and minimum-cycle checks aligned with a continuous run.
        self.hvac.thermostat_fsm.mode_start_at = decoded.last_mode_switch_at;
        self.hvac.thermostat_fsm.runtime_setpoints = decoded.runtime_setpoints;
        self.operating_mode = decoded.operating_mode;
        self.run_time_s = decoded.run_time_s;
        self.mode_override = decoded.mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        // Transient control state is not checkpointed: a restored unit must
        // resolve its own current-step schedules without retaining the
        // replaced run's preparation marker or parked error.
        self.hvac.clear_control_preparation();
        self.hvac.clear_duct_step_context();
        // `set_mode` records both timestamps together, so the persisted
        // switch time also restores the min-on/min-off clock's start.
        self.hvac.thermostat_fsm.mode_start_at = decoded.last_mode_switch_at;
        let _ = self.hvac.take_control_error();
        self.hvac.runtime.ideal_capacity_request_w = None;
        self.hvac.control_forced_off = false;
        if duct_modified {
            self.hvac.commit_duct_snapshot(duct);
        } else {
            self.hvac.commit_initial_duct_snapshot(duct);
        }
        let needs_humidity = self.hvac.dynamic_ducts_active();
        self.hvac
            .rebuild_thermal_ports(&mut self.ports, needs_humidity);
        self.hvac.runtime.last_speed_index = decoded.speed_index as usize;

        self.telemetry.insert(tk::FAN_KW, decoded.electric_w);
        self.telemetry.insert(tk::ELECTRIC_KW, decoded.electric_w);
        self.telemetry
            .insert(tk::FUEL_INPUT_W, decoded.fuel_input_w);
        self.telemetry
            .insert(tk::THERMAL_OUTPUT_W, decoded.thermal_output_w);
        self.telemetry
            .insert(tk::OPERATING_MODE, decoded.operating_mode.as_code());
        self.telemetry
            .insert(tk::SUPPLY_AIR_TEMP_C, self.hvac.config.supply_air_temp_c);
        self.telemetry.insert(tk::SPEED_INDEX, decoded.speed_index);
        self.telemetry
            .insert(tk::RUNTIME_FRACTION, decoded.runtime_fraction);
        self.telemetry
            .insert(tk::MAIN_POWER_KW, decoded.main_power_w);
        self.telemetry.insert(tk::DUCT_LOSS_W, decoded.duct_loss_w);
        self.telemetry.insert(tk::DUCT_INFILTRATION_W, 0.0);
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the gas step's own literal (fuel and speed
        // arms included): the flows from the checkpointed
        // `electric_w`/`thermal_output_w`/`fuel_input_w`, the mode from
        // the checkpointed `operating_mode`, the speed from the restored
        // `last_speed_index`, the setpoint from the restored thermostat
        // state. Same restore contract as the electric furnace.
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
                speed_index: Some(self.hvac.runtime.last_speed_index as u8),
                setpoint_c: Some(active_setpoint_c),
            },
            performance: CorePerformance {
                cop: None,
                main_power_w: Some(decoded.main_power_w),
            },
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
            "Gas Furnace",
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
            SimpleHeatingPreviewInputs {
                fan_power_w: self.fan_power_w,
                served_full_on_sensible_w: self.served_full_on_sensible_w(env),
            },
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
        if forced_off {
            return false;
        }
        if self.hvac.dynamic_ducts_active() {
            return self.use_ideal
                && simple_heating_dynamic_ideal_capacity_has_delivery(
                    &self.hvac,
                    env,
                    self.rated_capacity_w,
                    self.fan_power_w,
                    self.served_full_on_sensible_w(env),
                    solved_capacity_w,
                    BusAvailability::of(&env.grid, self.electrical_bus_id()).fraction(),
                    self.mode_override,
                );
        }
        simple_heating_ideal_capacity_has_delivery(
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
                "afue",
                self.fuel_efficiency,
                hares_types::Unit::Fraction,
            ),
        ]
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Electric Furnace",
        Box::new(|config| Box::new(ElectricFurnace::new(config))),
    );
    registry.register(
        "Gas Furnace",
        Box::new(|config| Box::new(GasFurnace::new(config))),
    );
}

fn electric_furnace_default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(24);
    telemetry.insert(tk::FAN_KW, 0.0);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::THERMAL_OUTPUT_W, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::SUPPLY_AIR_TEMP_C, 0.0);
    telemetry.insert(tk::HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
    telemetry.insert(tk::MAIN_POWER_KW, 0.0);
    telemetry.insert(tk::DUCT_LOSS_W, 0.0);
    telemetry.insert(tk::DUCT_INFILTRATION_W, 0.0);
    telemetry.insert(tk::SPEED_INDEX, 0.0);
    telemetry.insert(tk::SPEED_FRAC, 0.0);
    telemetry.insert(tk::PART_LOAD_RATIO, 0.0);
    telemetry.insert(tk::PART_LOAD_FACTOR, 0.0);
    telemetry.insert(tk::STARTUP_MULTIPLIER, 0.0);
    telemetry.insert(tk::DUTY_CYCLE, 0.0);
    telemetry.insert(tk::TIME_AT_CURRENT_SPEED_S, 0.0);
    telemetry.insert(tk::MODE_DURATION_S, 0.0);
    telemetry
}

fn gas_furnace_default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(26);
    telemetry.insert(tk::FAN_KW, 0.0);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::FUEL_INPUT_W, 0.0);
    telemetry.insert(tk::THERMAL_OUTPUT_W, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::SUPPLY_AIR_TEMP_C, 0.0);
    telemetry.insert(tk::HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SPEED_INDEX, 0.0);
    telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
    telemetry.insert(tk::MAIN_POWER_KW, 0.0);
    telemetry.insert(tk::DUCT_LOSS_W, 0.0);
    telemetry.insert(tk::DUCT_INFILTRATION_W, 0.0);
    telemetry.insert(tk::SPEED_FRAC, 0.0);
    telemetry.insert(tk::PART_LOAD_RATIO, 0.0);
    telemetry.insert(tk::PART_LOAD_FACTOR, 0.0);
    telemetry.insert(tk::STARTUP_MULTIPLIER, 0.0);
    telemetry.insert(tk::DUTY_CYCLE, 0.0);
    telemetry.insert(tk::TIME_AT_CURRENT_SPEED_S, 0.0);
    telemetry.insert(tk::MODE_DURATION_S, 0.0);
    telemetry
}

const DUCT_LOSS_DESCRIPTION: &str = "Nonnegative duct distribution loss: static gross capacity times (1 - DSE), or dynamic pre-duct delivery minus net conditioned delivery, clamped at zero on a net gain";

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
    ]
}

fn electric_furnace_telemetry_fields() -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::power_kw(tk::FAN_KW, "Electric furnace fan electric power").not_nullable(),
        TelemetryField::power_kw(tk::ELECTRIC_KW, "Electric furnace active power draw"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::power_w(
            tk::THERMAL_OUTPUT_W,
            "Delivered sensible heat to conditioned zone after duct DSE",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 1=Heating",
        ),
        TelemetryField::temp_c(
            tk::SUPPLY_AIR_TEMP_C,
            "Configured furnace supply-air temperature",
        ),
        TelemetryField::ratio(
            tk::RUNTIME_FRACTION,
            "Runtime fraction (duty cycle / PLR) [0..1]",
        )
        .not_nullable(),
        TelemetryField::power_kw(
            tk::MAIN_POWER_KW,
            "Main power (total_input - fan) per OCHRE HVAC.py:575",
        ),
        TelemetryField::power_w(tk::DUCT_LOSS_W, DUCT_LOSS_DESCRIPTION),
        TelemetryField::power_w(
            tk::DUCT_INFILTRATION_W,
            "Sensible load on the conditioned zone from duct-driven envelope infiltration",
        ),
        TelemetryField::code_code(
            tk::SPEED_INDEX,
            &["0", "1", "2", "3"],
            "Active heating speed stage index (0-based)",
        ),
        TelemetryField::ratio(
            tk::SPEED_FRAC,
            "Interpolation weight between speed stages [0..1]",
        ),
        TelemetryField::ratio(
            tk::PART_LOAD_RATIO,
            "Heating load fraction this timestep [0..1]",
        ),
        TelemetryField::ratio(
            tk::PART_LOAD_FACTOR,
            "Part-load factor for cycling degradation (PLF)",
        ),
        TelemetryField::ratio(
            tk::STARTUP_MULTIPLIER,
            "Capacity ramp multiplier on startup (1.0 for furnace)",
        ),
        TelemetryField::ratio(
            tk::DUTY_CYCLE,
            "Thermostat on/off fraction this timestep [0..1]",
        ),
        TelemetryField::timer_s(
            tk::TIME_AT_CURRENT_SPEED_S,
            "Seconds since the last speed-stage change",
        ),
        TelemetryField::timer_s(
            tk::MODE_DURATION_S,
            "Seconds since the last thermostat mode change",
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

fn gas_furnace_telemetry_fields() -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::power_kw(tk::FAN_KW, "Gas furnace fan-only electric power").not_nullable(),
        TelemetryField::power_kw(
            tk::ELECTRIC_KW,
            "Total electric power draw (fan-only for gas furnace)",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::power_w(
            tk::FUEL_INPUT_W,
            "Fuel input power derived from delivered capacity and fuel efficiency",
        ),
        TelemetryField::power_w(
            tk::THERMAL_OUTPUT_W,
            "Delivered sensible heat to conditioned zone after duct DSE",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 1=Heating",
        ),
        TelemetryField::temp_c(
            tk::SUPPLY_AIR_TEMP_C,
            "Configured furnace supply-air temperature",
        ),
        TelemetryField::code_code(
            tk::SPEED_INDEX,
            &["0", "1", "2", "3"],
            "Active heating speed stage index (0-based)",
        ),
        TelemetryField::ratio(
            tk::RUNTIME_FRACTION,
            "Runtime fraction (duty cycle / PLR) [0..1]",
        )
        .not_nullable(),
        TelemetryField::power_kw(
            tk::MAIN_POWER_KW,
            "Main power (gas input in kW) per OCHRE HVAC.py:575",
        ),
        TelemetryField::power_w(tk::DUCT_LOSS_W, DUCT_LOSS_DESCRIPTION),
        TelemetryField::power_w(
            tk::DUCT_INFILTRATION_W,
            "Sensible load on the conditioned zone from duct-driven envelope infiltration",
        ),
        TelemetryField::ratio(
            tk::SPEED_FRAC,
            "Interpolation weight between speed stages [0..1]",
        ),
        TelemetryField::ratio(
            tk::PART_LOAD_RATIO,
            "Heating load fraction this timestep [0..1]",
        ),
        TelemetryField::ratio(
            tk::PART_LOAD_FACTOR,
            "Part-load factor for cycling degradation (PLF)",
        ),
        TelemetryField::ratio(
            tk::STARTUP_MULTIPLIER,
            "Capacity ramp multiplier on startup (1.0 for furnace)",
        ),
        TelemetryField::ratio(
            tk::DUTY_CYCLE,
            "Thermostat on/off fraction this timestep [0..1]",
        ),
        TelemetryField::timer_s(
            tk::TIME_AT_CURRENT_SPEED_S,
            "Seconds since the last speed-stage change",
        ),
        TelemetryField::timer_s(
            tk::MODE_DURATION_S,
            "Seconds since the last thermostat mode change",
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
    use hares_physics::constants::W_PER_TON;
    use hares_types::{
        BoundaryPolicy, ControlSignal, CoreCapabilities, DRLevel, EnvironmentState, ExecutionStage,
        FuelType, GridState, HaresError, HvacControllerSnapshot, HvacControllerUpdate,
        OperatingMode, PortSlots, ScheduleSource, ThermalAccumulator, WeatherState, ZoneId,
        ZoneState, telemetry_keys as tk,
    };

    use super::{ElectricFurnace, FURNACE_CHECKPOINT_VERSION, FurnaceState, GasFurnace};

    use crate::hvac::heating_config::{DuctConfig, ElectricFurnaceConfig, GasFurnaceConfig};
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

    fn ef_config(capacity_w: f64, eir: f64) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir,
                capacity_w,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap()
    }

    fn gf_config(capacity_w: f64, afue: f64) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue,
                capacity_w,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap()
    }

    /// A malformed `setpoint.heating_setpoint_source` fails each furnace init
    /// through the contextual source parser, naming the equipment, key,
    /// received value, and serde error, rather than the generic whole-config
    /// deserialization error the typed boundary would raise first.
    #[test]
    fn furnace_inits_reject_a_malformed_setpoint_source_with_their_config_context() {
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
                    .init(&cfg, &env(20.0))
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
        assert_malformed_source!("GF", gf_config(10_000.0, 0.8), GasFurnace::new);
        assert_malformed_source!("EF", ef_config(10_000.0, 1.0), ElectricFurnace::new);
    }

    /// A non-positive `eir` fails the electric furnace init closed through the
    /// typed config validator, naming the field, rather than reaching physics.
    #[test]
    fn electric_furnace_init_rejects_non_positive_eir() {
        for eir in [0.0_f64, -1.0] {
            let cfg = ef_config(10_000.0, eir);
            let mut eq = ElectricFurnace::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(18.0))
                .expect_err("a non-positive eir must fail init");
            assert!(
                err.to_string().contains("eir"),
                "the error names eir: {err}"
            );
        }
    }

    /// Run one minute-long step of a gas furnace configured with the given
    /// HPXML load fraction, returning its telemetry and thermal ports.
    fn run_gas_furnace_step(fraction_load_served: Option<f64>) -> (GasFurnace, PortSlots) {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.80,
                capacity_w: 10_000.0,
                fan_power_w: Some(200.0),
                fraction_load_served,
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let env = env(18.0);
        let mut eq = GasFurnace::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (eq, ports)
    }

    /// Run one minute-long step of an electric furnace configured with the
    /// given HPXML load fraction, returning its telemetry and thermal ports.
    fn run_electric_furnace_step(
        fraction_load_served: Option<f64>,
    ) -> (ElectricFurnace, PortSlots) {
        let cfg = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir: 1.0,
                capacity_w: 10_000.0,
                fan_power_w: Some(200.0),
                fraction_load_served,
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let env = env(18.0);
        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (eq, ports)
    }

    #[test]
    fn a_checkpoint_whose_active_band_disagrees_with_the_configured_band_is_rejected() {
        let cfg = ef_config(10_000.0, 1.0);
        let mut saved = ElectricFurnace::new(cfg.clone());
        saved.init(&cfg, &env(20.0)).unwrap();
        saved.hvac.thermostat_fsm.thermostat.hysteresis_c = 0.0;
        let state = saved.save_state().unwrap();

        let mut restored = ElectricFurnace::new(cfg.clone());
        restored.init(&cfg, &env(20.0)).unwrap();
        let err = restored
            .load_state(&state)
            .expect_err("a zero active band disagrees with the configured band");
        assert!(
            matches!(err, hares_types::HaresError::Equipment(_)),
            "{err:?}"
        );
    }

    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        use hares_types::ControlSignal;

        // The heating path stores the deadband raw into hysteresis
        // (helpers.rs), stores MaxCapacityFraction raw (hvac_core), resolves
        // a non-finite IdealCapacity to duty 0 with no error, and the
        // thermostat path stores a NaN setpoint because every comparison
        // against NaN is false (the deadband auto-correct never fires). The
        // central validator rejects all of these on the checked path.
        let cfg = ef_config(8_000.0, 1.05);
        let mut eq = ElectricFurnace::new(cfg.clone());
        let state = env(18.0);
        eq.init(&cfg, &state).unwrap();

        for (bad, token) in [
            (
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(f64::NAN),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                },
                "setpoint",
            ),
            (
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: None,
                    deadband_c: Some(100.0),
                },
                "deadband",
            ),
            (
                ControlSignal::MaxCapacityFraction { fraction: 5.0 },
                "capacity",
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
    fn furnaces_forward_duct_step_context_to_their_hvac_core() {
        let ctx = hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.015,
            mechanical_supply_m3_s: 0.0,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Exhaust,
        };
        let mut electric = ElectricFurnace::new(ef_config(8_000.0, 1.0));
        electric.set_duct_step_context(ctx);
        assert_eq!(electric.hvac.duct_step_context, ctx);

        let mut gas = GasFurnace::new(gf_config(8_000.0, 0.9));
        gas.set_duct_step_context(ctx);
        assert_eq!(gas.hvac.duct_step_context, ctx);
    }

    #[test]
    fn electric_furnace_power_matches_capacity_times_eir() {
        let cfg = ef_config(8_000.0, 1.05);
        let mut eq = ElectricFurnace::new(cfg.clone());
        let mut state = env(18.0);
        eq.init(&cfg, &state).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&state);
        eq.step(&state, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!((ports.electrical.net_active_w() - 8400.0).abs() < 1.0);
        assert!((ports.thermal[0].sensible_gain_w - 8_000.0).abs() < 1e-9);

        state.current_time += ChronoDuration::minutes(1);
        ports.zero();
        eq.update_control(&state);
        eq.step(&state, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(ports.thermal[0].sensible_gain_w > 0.0);
    }

    #[test]
    fn partial_bus_availability_scales_electric_furnace_component_outputs() {
        let cfg = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir: 1.0,
                capacity_w: 10_000.0,
                fan_power_w: Some(200.0),
                ducts: DuctConfig {
                    dse_heat: Some(0.8),
                    ..DuctConfig::default()
                },
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let run = |state: &EnvironmentState| {
            let mut eq = ElectricFurnace::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            eq.update_control(state);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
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

        for key in [tk::FAN_KW, tk::MAIN_POWER_KW, tk::DUCT_LOSS_W] {
            let full_value = full.0.telemetry().get(key).unwrap();
            let partial_value = partial.0.telemetry().get(key).unwrap();
            assert!(full_value > 0.0, "fixture: {key} must be active");
            assert!(
                (partial_value - full_value * 0.5).abs() < 1e-9 * full_value,
                "{key} must follow the energized fraction: full {full_value}, partial {partial_value}"
            );
        }
        assert!(
            (partial.1.electrical.switchover_unserved_w
                - (full.1.electrical.load_power_w - partial.1.electrical.load_power_w))
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn partial_bus_availability_scales_gas_furnace_fuel_and_heat() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(200.0),
                zone_id: Some(1),
                ducts: DuctConfig {
                    dse_heat: Some(0.8),
                    ..DuctConfig::default()
                },
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let run = |state: &EnvironmentState| {
            let mut eq = GasFurnace::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            eq.update_control(state);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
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
            tk::FUEL_INPUT_W,
            tk::THERMAL_OUTPUT_W,
            tk::MAIN_POWER_KW,
            tk::DUCT_LOSS_W,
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
            (partial.1.fuel.get(hares_types::FuelType::Gas)
                - full.1.fuel.get(hares_types::FuelType::Gas) * 0.5)
                .abs()
                < 1e-9
        );
        assert!(
            (partial.1.thermal[0].sensible_gain_w - full.1.thermal[0].sensible_gain_w * 0.5).abs()
                < 1e-9
        );
    }

    #[test]
    fn gas_furnace_energy_balance_tracks_fuel_plus_fan() {
        const RATED_CAPACITY_W: f64 = 10_000.0;
        const AFUE: f64 = 0.8;
        const FAN_POWER_W: f64 = 400.0;
        const EXPECTED_FUEL_INPUT_W: f64 = RATED_CAPACITY_W / AFUE;
        const EXPECTED_FAN_W: f64 = FAN_POWER_W;
        const EXPECTED_SENSIBLE_GAIN_W: f64 = RATED_CAPACITY_W + FAN_POWER_W;

        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: AFUE,
                capacity_w: RATED_CAPACITY_W,
                fan_power_w: Some(FAN_POWER_W),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!((ports.fuel.get(hares_types::FuelType::Gas) - EXPECTED_FUEL_INPUT_W).abs() < 1e-6);
        assert!((ports.electrical.net_active_w() - EXPECTED_FAN_W).abs() < 1.0);
        assert!((ports.thermal[0].sensible_gain_w - EXPECTED_SENSIBLE_GAIN_W).abs() < 1e-6);
    }

    /// Grid outage (de-energized bus): a gas furnace cannot run — the blower
    /// and burner controls are electric, so no fuel is burned and no heat is
    /// delivered (unlike a gas storage water heater, whose burner needs no
    /// electricity). Islanded homes keep an energized bus and keep heating.
    #[test]
    fn grid_outage_forces_gas_furnace_off_and_islanded_home_keeps_heating() {
        let cfg = gf_config(10_000.0, 0.8);
        let mut eq = GasFurnace::new(cfg.clone());
        let env_nominal = env(18.0);
        eq.init(&cfg, &env_nominal).unwrap();

        // Baseline: heating call burns fuel and delivers heat.
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env_nominal);
        eq.step(&env_nominal, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(ports.fuel.get(hares_types::FuelType::Gas) > 0.0);
        assert!(ports.thermal[0].sensible_gain_w > 0.0);

        // Utility outage, no backup: no fuel, no heat, no fan.
        let mut env_outage = env(18.0);
        env_outage.grid.voltage_pu = 0.0;
        env_outage.current_time += ChronoDuration::minutes(1);
        assert_eq!(eq.update_control(&env_outage), OperatingMode::Off);
        ports.zero();
        eq.step(&env_outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(ports.fuel.get(hares_types::FuelType::Gas), 0.0);
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);

        // Islanded: bus held at nominal by a backup source → keeps heating.
        let mut env_islanded = env(18.0);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        env_islanded.current_time += ChronoDuration::minutes(2);
        assert_eq!(eq.update_control(&env_islanded), OperatingMode::Heating);
        ports.zero();
        eq.step(&env_islanded, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(ports.fuel.get(hares_types::FuelType::Gas) > 0.0);
        assert!(ports.thermal[0].sensible_gain_w > 0.0);

        // Restoration: heating resumes.
        let mut env_restored = env(18.0);
        env_restored.current_time += ChronoDuration::minutes(3);
        assert_eq!(eq.update_control(&env_restored), OperatingMode::Heating);
    }

    /// Electric furnace during an outage: elements and blower are dead —
    /// forced off at the control level; resumes after restoration.
    #[test]
    fn grid_outage_forces_electric_furnace_off() {
        let cfg = ef_config(8_000.0, 1.0);
        let mut eq = ElectricFurnace::new(cfg.clone());
        let env_nominal = env(18.0);
        eq.init(&cfg, &env_nominal).unwrap();

        let mut env_outage = env(18.0);
        env_outage.grid.voltage_pu = 0.0;
        assert_eq!(eq.update_control(&env_outage), OperatingMode::Off);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env_outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);

        // Restoration: heating resumes.
        let mut env_restored = env(18.0);
        env_restored.current_time += ChronoDuration::minutes(1);
        assert_eq!(eq.update_control(&env_restored), OperatingMode::Heating);
        ports.zero();
        eq.step(&env_restored, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(ports.electrical.net_active_w() > 0.0);
        assert!(ports.thermal[0].sensible_gain_w > 0.0);
    }

    #[test]
    fn gas_furnace_init_without_explicit_fan_power_computes_default() {
        let capacity_w = 3.0 * W_PER_TON;
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w,
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg.clone());
        eq.init(&cfg, &env(18.0)).expect("gas furnace init");

        let expected_airflow_m3_s = eq.hvac.config.airflow_m3_s_per_w * capacity_w;
        let expected = eq.hvac.fan_power_w(expected_airflow_m3_s);
        assert!((eq.fan_power_w - expected).abs() < 1e-9);
        assert!(eq.fan_power_w > 0.0);
    }

    #[test]
    fn gas_furnace_init_explicit_fan_power_takes_precedence() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 3.0 * W_PER_TON,
                fan_power_w: Some(500.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg.clone());
        eq.init(&cfg, &env(18.0)).expect("gas furnace init");

        assert!((eq.fan_power_w - 500.0).abs() < 1e-9);
    }

    /// The SI specific fan power wins over the absolute `fan_power_w` on the
    /// gas furnace: the two channels cannot disagree when both are declared.
    #[test]
    fn gas_furnace_specific_fan_power_takes_precedence_over_absolute() {
        const CAPACITY_W: f64 = 10_000.0;
        const SPECIFIC_W_PER_M3_S: f64 = 1_000.0;
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: CAPACITY_W,
                fan_power_w: Some(500.0),
                fan_power_w_per_m3_s: Some(SPECIFIC_W_PER_M3_S),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg.clone());
        eq.init(&cfg, &env(18.0)).expect("gas furnace init");

        let airflow_m3_s = eq.hvac.config.airflow_m3_s_per_w * CAPACITY_W;
        assert!(
            (eq.fan_power_w - SPECIFIC_W_PER_M3_S * airflow_m3_s).abs() < 1e-9,
            "the specific value must win over the absolute 500 W, got {}",
            eq.fan_power_w
        );
    }

    /// The electric furnace honours the same specific-over-absolute precedence.
    #[test]
    fn electric_furnace_specific_fan_power_takes_precedence_over_absolute() {
        const CAPACITY_W: f64 = 8_000.0;
        const SPECIFIC_W_PER_M3_S: f64 = 900.0;
        let cfg = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir: 1.0,
                capacity_w: CAPACITY_W,
                fan_power_w: Some(400.0),
                fan_power_w_per_m3_s: Some(SPECIFIC_W_PER_M3_S),
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &env(18.0)).expect("electric furnace init");

        let airflow_m3_s = eq.hvac.config.airflow_m3_s_per_w * CAPACITY_W;
        assert!(
            (eq.fan_power_w - SPECIFIC_W_PER_M3_S * airflow_m3_s).abs() < 1e-9,
            "the specific value must win over the absolute 400 W, got {}",
            eq.fan_power_w
        );
    }

    /// A gravity furnace's `0.0` specific fan power stays zero through
    /// stepping: the burner still fires, but the blower draws nothing.
    #[test]
    fn gas_furnace_gravity_specific_fan_power_delivers_no_fan_electricity() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w_per_m3_s: Some(0.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).expect("gas furnace init");
        assert_eq!(eq.fan_power_w, 0.0, "0.0 must not fall back to the default");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("gravity furnace step");

        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "a gravity furnace draws no blower power"
        );
        assert!(
            ports.fuel.get(hares_types::FuelType::Gas) > 0.0,
            "the gravity furnace still burns fuel"
        );
    }

    /// Re-initializing a furnace without either fan-power channel resets the
    /// core to `DEFAULT_FAN_POWER_W_PER_M3_S` rather than keeping the first
    /// init's value, so repeated init calls on one object are idempotent.
    #[test]
    fn furnace_reinit_without_specific_fan_power_resets_to_default() {
        let capacity_w = 3.0 * W_PER_TON;
        let with_specific = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w,
                fan_power_w_per_m3_s: Some(1_000.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let without = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w,
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(with_specific.clone());
        eq.init(&with_specific, &env(18.0)).expect("first init");
        let airflow_m3_s = eq.hvac.config.airflow_m3_s_per_w * capacity_w;
        assert!((eq.fan_power_w - 1_000.0 * airflow_m3_s).abs() < 1e-9);

        eq.init(&without, &env(18.0)).expect("second init");
        // 0.365 W per cubic foot per minute, expressed in SI.
        let expected_default = 773.391_201_200_600_1 * airflow_m3_s;
        assert!(
            (eq.fan_power_w - expected_default).abs() < 1e-9,
            "a re-init without a fan-power channel resets to the rated default: \
             expected {expected_default}, got {}",
            eq.fan_power_w
        );
        assert!(
            (eq.fan_power_w - 1_000.0 * airflow_m3_s).abs() > 1.0,
            "the first init's specific value must be cleared"
        );
    }

    /// A negative specific fan power is rejected at init, naming the field.
    #[test]
    fn gas_furnace_init_rejects_negative_specific_fan_power() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w_per_m3_s: Some(-0.5),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0))
            .expect_err("a negative specific fan power is rejected");
        assert!(
            err.to_string().contains("fan_power_w_per_m3_s"),
            "the error names the field: {err}"
        );
    }

    /// Fuel consumption is independent of duct DSE -- the furnace burns the same
    /// gas regardless of duct losses. Only the zone thermal delivery is reduced.
    #[test]
    fn gas_furnace_fuel_is_independent_of_duct_dse() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: DuctConfig {
                    dse_heat: Some(0.8),
                    ..DuctConfig::default()
                },
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).expect("gas furnace init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.fuel.get(hares_types::FuelType::Gas) - 12_500.0).abs() < 1e-6,
            "fuel should be capacity/efficiency, not capacity*dse/efficiency"
        );
        assert!(
            (ports.thermal[0].sensible_gain_w - 8_000.0).abs() < 1e-6,
            "zone thermal = capacity * DSE"
        );
    }

    #[test]
    fn electric_furnace_supply_air_temp_is_set_after_init() {
        let cfg = ef_config(8_000.0, 1.0);
        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &env(20.0)).unwrap();
        assert!(
            eq.hvac.config.supply_air_temp_c > 0.0,
            "supply_air_temp_c must be set after init"
        );
    }

    /// Checkpoint restore contract (both furnace variants): a restored
    /// core output must satisfy the workspace's own
    /// `validate_core_contract` (presence rules and the mode/flow guard).
    /// Pre-fix, the restore published `CoreOutput::default()` — all fields
    /// `None` against the declared capabilities (electric:
    /// ELECTRIC/REACTIVE/HAS_MODE/THERMAL/HAS_SETPOINT; gas: plus FUEL and
    /// HAS_SPEED).
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        // Electric furnace face.
        {
            let cfg = ef_config(8_000.0, 1.05);
            let mut eq = ElectricFurnace::new(cfg.clone());
            let env = env(18.0);
            eq.init(&cfg, &env).unwrap();
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.update_control(&env);
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let state = eq.save_state().unwrap();

            let mut restored = ElectricFurnace::new(cfg);
            restored.init(&ef_config(8_000.0, 1.05), &env).unwrap();
            restored.load_state(&state).unwrap();
            hares_types::validate_core_contract(
                restored.descriptor(),
                restored.core_output(),
                &mut Vec::new(),
            )
            .expect("an electric furnace checkpoint must restore a contract-valid output");
        }
        // Gas furnace face (the fuel and speed arms).
        {
            let cfg = EquipmentConfig::from_typed(
                "GF".to_string(),
                "Gas Furnace".to_string(),
                GasFurnaceConfig {
                    design_airflow_m3_s: None,
                    afue: 0.8,
                    capacity_w: 10_000.0,
                    fan_power_w: Some(0.0),
                    zone_id: Some(1),
                    ..GasFurnaceConfig::default()
                },
            )
            .unwrap();
            let mut eq = GasFurnace::new(cfg.clone());
            let env = env(18.0);
            eq.init(&cfg, &env).unwrap();
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.update_control(&env);
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let state = eq.save_state().unwrap();

            let gas_cfg = EquipmentConfig::from_typed(
                "GF".to_string(),
                "Gas Furnace".to_string(),
                GasFurnaceConfig {
                    design_airflow_m3_s: None,
                    afue: 0.8,
                    capacity_w: 10_000.0,
                    fan_power_w: Some(0.0),
                    zone_id: Some(1),
                    ..GasFurnaceConfig::default()
                },
            )
            .unwrap();
            let mut restored = GasFurnace::new(gas_cfg);
            restored.init(&cfg, &env).unwrap();
            restored.load_state(&state).unwrap();
            hares_types::validate_core_contract(
                restored.descriptor(),
                restored.core_output(),
                &mut Vec::new(),
            )
            .expect("a gas furnace checkpoint must restore a contract-valid output");
        }
    }

    #[test]
    fn checkpoint_restore_preserves_min_on_hold() {
        let mut electric = ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            eir: 1.0,
            capacity_w: 8_000.0,
            fan_power_w: Some(0.0),
            zone_id: Some(1),
            ..ElectricFurnaceConfig::default()
        };
        electric.setpoint.min_on_time_s = Some(180.0);
        let electric =
            EquipmentConfig::from_typed("EF".to_string(), "Electric Furnace".to_string(), electric)
                .unwrap();
        let mut gas = GasFurnaceConfig {
            design_airflow_m3_s: None,
            afue: 0.8,
            capacity_w: 10_000.0,
            fan_power_w: Some(0.0),
            zone_id: Some(1),
            ..GasFurnaceConfig::default()
        };
        gas.setpoint.min_on_time_s = Some(180.0);
        let gas =
            EquipmentConfig::from_typed("GF".to_string(), "Gas Furnace".to_string(), gas).unwrap();

        let registry = EquipmentRegistry::new();
        for (kind, cfg) in [("Electric Furnace", electric), ("Gas Furnace", gas)] {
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

    #[test]
    fn furnace_state_round_trip_preserves_mode_and_outputs() {
        let cfg = ef_config(8_000.0, 1.05);
        let mut eq = ElectricFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = ElectricFurnace::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.telemetry().get(tk::ELECTRIC_KW),
            eq.telemetry().get(tk::ELECTRIC_KW)
        );
    }

    #[test]
    fn gas_furnace_state_round_trip_preserves_mode_and_outputs() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = GasFurnace::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(
            restored.telemetry().get(tk::ELECTRIC_KW),
            eq.telemetry().get(tk::ELECTRIC_KW)
        );
    }

    #[test]
    fn ashrae_152_dse_identity() {
        let cfg_dse = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: DuctConfig {
                    dse_heat: Some(0.8),
                    ..DuctConfig::default()
                },
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq = GasFurnace::new(cfg_dse.clone());
        let env = env(18.0);
        eq.init(&cfg_dse, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - 8_000.0).abs() < 1e-6,
            "ASHRAE 152: 10kW * DSE=0.8 should deliver 8kW, got {}",
            ports.thermal[0].sensible_gain_w,
        );

        let cfg_perfect = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: DuctConfig {
                    dse_heat: Some(1.0),
                    ..DuctConfig::default()
                },
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();

        let mut eq_perfect = GasFurnace::new(cfg_perfect.clone());
        eq_perfect.init(&cfg_perfect, &env).unwrap();

        let mut ports_perfect = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_perfect.update_control(&env);
        eq_perfect
            .step(&env, Duration::from_secs(60), &mut ports_perfect)
            .unwrap();
        assert!(
            (ports_perfect.thermal[0].sensible_gain_w - 10_000.0).abs() < 1e-6,
            "ASHRAE 152: DSE=1.0 should deliver full capacity",
        );
    }

    #[test]
    fn gas_furnace_writes_fuel_input_w_telemetry_key() {
        let cfg = gf_config(10_000.0, 0.9);
        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let fuel_input_w = eq
            .telemetry()
            .get(tk::FUEL_INPUT_W)
            .expect("furnace must write fuel_input_w telemetry key");
        assert!(
            fuel_input_w > 0.0,
            "fuel_input_w must be positive during heating; got {fuel_input_w}"
        );
        assert!(
            eq.telemetry().get("gas_consumption_w").is_none(),
            "gas_consumption_w must not be a telemetry key on furnace"
        );
    }

    #[test]
    fn raw_config_rejected_for_gas_furnace_with_typed_diagnostic() {
        let cfg = EquipmentConfig::raw(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            std::collections::HashMap::new(),
        );
        let mut eq = GasFurnace::new(cfg.clone());
        let result = eq.init(&cfg, &env(18.0));
        let err = result.expect_err("raw gas furnace config must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("Gas Furnace requires typed config"));
        assert!(msg.contains("from_typed"));
    }

    #[test]
    fn raw_config_rejected_for_electric_furnace_with_typed_diagnostic() {
        let cfg = EquipmentConfig::raw(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            std::collections::HashMap::new(),
        );
        let mut eq = ElectricFurnace::new(cfg.clone());
        let result = eq.init(&cfg, &env(18.0));
        let err = result.expect_err("raw electric furnace config must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("Electric Furnace requires typed config"));
        assert!(msg.contains("from_typed"));
    }

    #[test]
    fn registry_includes_furnace_aliases_and_thermal_stage() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Electric Furnace").is_some());
        assert!(registry.get("Gas Furnace").is_some());

        let cfg = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir: 1.0,
                capacity_w: 5_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let eq = registry.create("Electric Furnace", cfg).unwrap();
        assert_eq!(eq.descriptor().stage, ExecutionStage::Thermal);
    }

    #[test]
    fn electric_furnace_ideal_capacity_control_scales_output() {
        let cfg = ef_config(8_000.0, 1.0);
        let mut eq = ElectricFurnace::new(cfg.clone());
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
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - 4_000.0).abs() < 1e-6,
            "IdealCapacity must scale electric-furnace thermal output to commanded value"
        );
    }

    /// A furnace config with a ducted distribution system: the heat-side DSE,
    /// an optional external duct zone, and an optional declared load fraction.
    fn ducted_furnace_config(
        class: &str,
        capacity_w: f64,
        dse: f64,
        fraction_load_served: Option<f64>,
        duct_zone_id: Option<u16>,
    ) -> EquipmentConfig {
        let ducts = DuctConfig {
            dse_heat: Some(dse),
            duct_zone_id,
            ..DuctConfig::default()
        };
        match class {
            "Gas Furnace" => EquipmentConfig::from_typed(
                "GF".to_string(),
                "Gas Furnace".to_string(),
                GasFurnaceConfig {
                    design_airflow_m3_s: None,
                    afue: 0.8,
                    capacity_w,
                    fan_power_w: Some(0.0),
                    fraction_load_served,
                    zone_id: Some(1),
                    ducts,
                    ..GasFurnaceConfig::default()
                },
            )
            .unwrap(),
            "Electric Furnace" => EquipmentConfig::from_typed(
                "EF".to_string(),
                "Electric Furnace".to_string(),
                ElectricFurnaceConfig {
                    design_airflow_m3_s: None,
                    eir: 1.0,
                    capacity_w,
                    fan_power_w: Some(0.0),
                    fraction_load_served,
                    zone_id: Some(1),
                    ducts,
                    ..ElectricFurnaceConfig::default()
                },
            )
            .unwrap(),
            other => panic!("no ducted furnace config for {other}"),
        }
    }

    /// What one ducted ideal-capacity step delivered: the served-zone and
    /// duct-zone sensible gains [W], the delivery predicate the solver
    /// interlock reads, and the resolved operating mode.
    struct IdealFurnaceOutcome {
        served_w: f64,
        duct_w: f64,
        has_delivery: bool,
        operating_mode: OperatingMode,
    }

    /// Initialize the named furnace class with `cfg`, apply one ideal-capacity
    /// request, and run a single 60 s step. Zone 1 is the served zone and zone
    /// 3 the duct zone.
    fn run_ideal_furnace_step(
        class: &str,
        cfg: &EquipmentConfig,
        requested_capacity_w: f64,
    ) -> IdealFurnaceOutcome {
        let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
        let env = env(18.0);
        eq.init(cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: requested_capacity_w,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, requested_capacity_w);
        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(3)),
            ],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let mode_code = eq.telemetry().get(tk::OPERATING_MODE).unwrap() as u8;
        IdealFurnaceOutcome {
            served_w: ports.thermal[0].sensible_gain_w,
            duct_w: ports.thermal[1].sensible_gain_w,
            has_delivery,
            operating_mode: OperatingMode::try_from(mode_code).unwrap(),
        }
    }

    /// Tier 1 explicit DSE is a direct capacity multiplier: the served zone
    /// receives the solved load and the `(1 - DSE)` share is discarded
    /// outdoors, never deposited into a modeled duct zone.
    #[test]
    fn explicit_dse_ideal_capacity_discards_loss_outdoors() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = ducted_furnace_config(class, 10_000.0, 0.80, None, Some(3));
            let out = run_ideal_furnace_step(class, &cfg, 4_000.0);
            assert!(
                (out.served_w - 4_000.0).abs() < 1e-9,
                "{class}: served zone must receive the solved 4000 W, got {}",
                out.served_w
            );
            assert_eq!(
                out.duct_w, 0.0,
                "{class}: explicit DSE must discard losses outdoors with zero duct-zone DuctLoss"
            );
            assert!(out.has_delivery, "{class}: the solved load is deliverable");
        }
    }

    /// A request above the rated served capacity saturates the pre-DSE output
    /// at rated capacity instead of inflating the duty cycle past 1.0.
    #[test]
    fn ducted_ideal_capacity_saturates_at_rated_capacity() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = ducted_furnace_config(class, 10_000.0, 0.80, None, Some(3));
            let out = run_ideal_furnace_step(class, &cfg, 20_000.0);
            assert!(
                (out.served_w - 8_000.0).abs() < 1e-9,
                "{class}: saturated served delivery is rated * dse, got {}",
                out.served_w
            );
            assert_eq!(
                out.duct_w, 0.0,
                "{class}: Tier-1 explicit DSE discards saturation loss outdoors"
            );
        }
    }

    /// The declared load fraction does not scale the ideal request: a unit
    /// declared to serve half its axis load still delivers the full solved
    /// served load, matching the roster-frozen sequential allocation contract.
    #[test]
    fn ducted_ideal_capacity_ignores_declared_load_fraction() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = ducted_furnace_config(class, 10_000.0, 0.80, Some(0.5), Some(3));
            let out = run_ideal_furnace_step(class, &cfg, 4_000.0);
            assert!(
                (out.served_w - 4_000.0).abs() < 1e-9,
                "{class}: a 0.5 load fraction must not scale the solved 4000 W, got {}",
                out.served_w
            );
            assert!(out.has_delivery, "{class}");
        }
    }

    /// A zero or wrong-sign ideal request holds the unit off: no duty, no
    /// delivery, and a false delivery predicate.
    #[test]
    fn ducted_ideal_capacity_holds_off_on_non_positive_request() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = ducted_furnace_config(class, 10_000.0, 0.80, None, Some(3));
            for request in [0.0, -4_000.0] {
                let out = run_ideal_furnace_step(class, &cfg, request);
                assert_eq!(
                    out.served_w, 0.0,
                    "{class}: request {request} serves nothing"
                );
                assert_eq!(out.duct_w, 0.0, "{class}: request {request} loses nothing");
                assert!(
                    !out.has_delivery,
                    "{class}: request {request} is not deliverable"
                );
            }
        }
    }

    /// A static zero or wrong-sign request is an off step, not compressor or
    /// burner runtime carried by the latched thermostat call.
    #[test]
    fn static_ideal_capacity_holdoff_accumulates_no_runtime() {
        macro_rules! check {
            ($class:ty, $name:literal) => {{
                let cfg = ducted_furnace_config($name, 10_000.0, 0.80, None, Some(3));
                let environment = env(18.0);
                for request in [0.0, -4_000.0] {
                    let mut eq = <$class>::new(cfg.clone());
                    eq.init(&cfg, &environment).unwrap();
                    eq.apply_control(&ControlSignal::IdealCapacity {
                        capacity_w: request,
                        degraded: false,
                    })
                    .unwrap();
                    assert_eq!(eq.update_control(&environment), OperatingMode::Heating);
                    let mut ports = PortSlots::from_declarations(eq.ports());
                    eq.step(&environment, Duration::from_secs(60), &mut ports)
                        .unwrap();
                    assert_eq!(
                        eq.run_time_s,
                        0.0,
                        "{}: request {request} must not accumulate runtime",
                        stringify!($class)
                    );
                }
            }};
        }
        check!(GasFurnace, "Gas Furnace");
        check!(ElectricFurnace, "Electric Furnace");
    }

    /// A non-dynamic furnace's preview agrees with its committing pass on an
    /// arrived zero ideal request: both hold off with no delivered heat, while
    /// a positive request previews and delivers.
    #[test]
    fn static_furnace_zero_ideal_request_holds_off_preview_and_step() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = ducted_furnace_config(class, 10_000.0, 1.0, None, None);
            let environment = env(18.0);
            for (request, expected_call) in [(0.0, false), (4_000.0, true)] {
                let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &environment).unwrap();
                eq.prepare_control(&environment);
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: request,
                    degraded: false,
                })
                .unwrap();

                assert_eq!(
                    eq.preview_hvac_call(&environment),
                    expected_call,
                    "{class}: request {request} W preview"
                );
                eq.update_control(&environment);
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&environment, Duration::from_secs(60), &mut ports)
                    .unwrap();
                assert_eq!(
                    eq.core_output().flows.thermal_output_w.unwrap() > 0.0,
                    expected_call,
                    "{class}: request {request} W stepped delivery"
                );
            }
        }
    }

    /// A forced `Heating` override re-arms full duty in the committing control
    /// pass, so a non-dynamic furnace previews and delivers heat beside an
    /// arrived zero ideal request.
    #[test]
    fn forced_heating_override_keeps_furnace_call_beside_zero_ideal_request() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = ducted_furnace_config(class, 10_000.0, 1.0, None, None);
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
                "{class}: the forced heating override keeps the furnace call active"
            );
            assert_eq!(
                eq.update_control(&environment),
                OperatingMode::Heating,
                "{class}"
            );
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(
                eq.core_output().flows.thermal_output_w,
                Some(10_000.0),
                "{class}: the forced heating commit must deliver rated output"
            );
        }
    }

    /// Unity-DSE furnaces stay bit-identical: the solved load passes through
    /// the pre-DSE inversion unchanged and lands in the served zone exactly.
    #[test]
    fn unity_dse_ideal_capacity_delivers_the_request_bit_identically() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            for (dse, duct_zone_id) in [(1.0, None), (0.80, Some(1))] {
                // A duct in the served zone forces effective DSE to 1.0 even
                // when the configured DSE is below 1.0.
                let cfg = ducted_furnace_config(class, 10_000.0, dse, None, duct_zone_id);
                let out = run_ideal_furnace_step(class, &cfg, 4_000.0);
                assert_eq!(
                    out.served_w.to_bits(),
                    4_000.0f64.to_bits(),
                    "{class} (dse={dse}): unity DSE must deliver the request bit-identically, got {}",
                    out.served_w
                );
                assert_eq!(
                    out.duct_w, 0.0,
                    "{class} (dse={dse}): no external duct zone"
                );
            }
        }
    }

    /// A zero duct efficiency fails closed: the delivery predicate is false,
    /// the step delivers nothing, and the unit resolves to `Standby`.
    #[test]
    fn zero_dse_ideal_capacity_fails_closed() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = ducted_furnace_config(class, 10_000.0, 0.0, None, Some(3));
            let out = run_ideal_furnace_step(class, &cfg, 4_000.0);
            assert_eq!(out.served_w, 0.0, "{class}: zero DSE serves nothing");
            assert_eq!(out.duct_w, 0.0, "{class}: zero DSE loses nothing");
            assert!(!out.has_delivery, "{class}: zero DSE is not deliverable");
            assert_eq!(
                out.operating_mode,
                OperatingMode::Standby,
                "{class}: a zero-DSE ideal request must hold Standby"
            );
        }
    }

    /// The declared load fraction no longer scales a gas furnace's delivered
    /// heat, fuel input, or blower draw: a positive fraction delivers the
    /// same output as the full-fraction reference, and a zero fraction
    /// delivers and meters nothing.
    #[test]
    fn gas_furnace_load_fraction_does_not_scale_delivery_or_metering() {
        let (full, full_ports) = run_gas_furnace_step(Some(1.0));
        let (half, half_ports) = run_gas_furnace_step(Some(0.5));
        let (zero, zero_ports) = run_gas_furnace_step(Some(0.0));

        for (label, key) in [
            ("thermal", tk::THERMAL_OUTPUT_W),
            ("fuel", tk::FUEL_INPUT_W),
            ("fan", tk::FAN_KW),
            ("electric", tk::ELECTRIC_KW),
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
            "load fraction 0.5 must not scale the thermal port"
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

    /// The declared load fraction no longer scales an electric furnace's
    /// delivered heat, element draw, or blower draw: a positive fraction
    /// delivers the same output as the full-fraction reference, and a zero
    /// fraction delivers and meters nothing.
    #[test]
    fn electric_furnace_load_fraction_does_not_scale_delivery_or_metering() {
        let (full, full_ports) = run_electric_furnace_step(Some(1.0));
        let (half, half_ports) = run_electric_furnace_step(Some(0.5));
        let (zero, zero_ports) = run_electric_furnace_step(Some(0.0));

        for (label, key) in [
            ("thermal", tk::THERMAL_OUTPUT_W),
            ("electric", tk::ELECTRIC_KW),
            ("fan", tk::FAN_KW),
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
            "load fraction 0.5 must not scale the thermal port"
        );
        assert!(
            (half_ports.electrical.net_active_w() - full_ports.electrical.net_active_w()).abs()
                < 1e-6,
            "load fraction 0.5 must not scale the electrical port"
        );
        assert_eq!(zero_ports.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(zero_ports.electrical.net_active_w(), 0.0);
    }

    #[test]
    fn electric_furnace_telemetry_fields_declares_fan_w() {
        use super::electric_furnace_telemetry_fields;
        let fields = electric_furnace_telemetry_fields();
        assert!(
            fields.iter().any(|f| f.name == tk::FAN_KW),
            "electric furnace telemetry_fields must declare FAN_KW"
        );
    }

    /// Gas furnaces and electric furnaces have no compressor startup transient.
    /// OCHRE only applies startup capacity degradation (c_d) to heat pumps and
    /// cooling equipment; furnaces must have c_d == 0.0 after init.
    #[test]
    fn furnaces_have_no_startup_capacity_degradation() {
        let gas_cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut gas_eq = GasFurnace::new(gas_cfg.clone());
        gas_eq.init(&gas_cfg, &env(18.0)).unwrap();
        assert_eq!(
            gas_eq.hvac.runtime.startup.c_d, 0.0,
            "gas furnace must have startup c_d == 0.0 after init"
        );

        let elec_cfg = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir: 1.0,
                capacity_w: 8_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut elec_eq = ElectricFurnace::new(elec_cfg.clone());
        elec_eq.init(&elec_cfg, &env(18.0)).unwrap();
        assert_eq!(
            elec_eq.hvac.runtime.startup.c_d, 0.0,
            "electric furnace must have startup c_d == 0.0 after init"
        );
    }

    #[test]
    fn gas_furnace_two_speed_stage_capacities_and_eirs_are_wired() {
        let low_cap_w = 6_500.0;
        let high_cap_w = 10_000.0;
        let low_eir = 1.0 / 0.78;
        let high_eir = 1.0 / 0.80;
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.80,
                capacity_w: high_cap_w,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                number_of_speeds: 2,
                stage_heating_capacities_w: Some(vec![low_cap_w, high_cap_w]),
                stage_heating_eirs: Some(vec![low_eir, high_eir]),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(cfg.clone());
        eq.init(&cfg, &env(18.0)).unwrap();

        assert_eq!(
            eq.hvac.config.heating_capacities_w.len(),
            2,
            "two-speed furnace must have two capacity stages"
        );
        assert!(
            (eq.hvac.config.heating_capacities_w[0] - low_cap_w).abs() < 1e-9,
            "low stage capacity must match stage_heating_capacities_w[0]"
        );
        assert!(
            (eq.hvac.config.heating_capacities_w[1] - high_cap_w).abs() < 1e-9,
            "high stage capacity must match stage_heating_capacities_w[1]"
        );
        assert_eq!(
            eq.hvac.config.eir_by_stage.len(),
            2,
            "two-speed furnace must have two EIR stages"
        );
        assert!(
            (eq.hvac.config.eir_by_stage[0] - low_eir).abs() < 1e-9,
            "low stage EIR must match stage_heating_eirs[0]"
        );
        assert!(
            (eq.hvac.config.eir_by_stage[1] - high_eir).abs() < 1e-9,
            "high stage EIR must match stage_heating_eirs[1]"
        );
    }

    /// The stage ladder is the control's channel, not the delivered
    /// capacity: the step scales the unit's rated capacity (the config's
    /// `capacity_w`) by the duty cycle and divides it by the config's
    /// `afue` for the fuel, while the ladder feeds the staging. A ladder
    /// whose top stage differs from the rated capacity therefore delivers
    /// the rated capacity and burns `capacity_w / afue`, which is why both
    /// fields are live overrides and neither shadows the other.
    #[test]
    fn a_gas_furnace_stage_ladder_does_not_replace_the_rated_capacity() {
        const RATED_CAPACITY_W: f64 = 12_000.0;
        const AFUE: f64 = 0.8;
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: AFUE,
                capacity_w: RATED_CAPACITY_W,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                number_of_speeds: 2,
                stage_heating_capacities_w: Some(vec![6_500.0, 10_000.0]),
                stage_heating_eirs: Some(vec![1.0 / 0.78, 1.0 / 0.80]),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        assert_eq!(
            eq.hvac.config.heating_capacities_w,
            vec![6_500.0, 10_000.0],
            "the ladder is the stage table the control reads"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            (ports.thermal[0].sensible_gain_w - RATED_CAPACITY_W).abs() < 1e-6,
            "the delivered capacity is the rated scalar, not the ladder's top \
             stage: got {} W",
            ports.thermal[0].sensible_gain_w
        );
        assert!(
            (ports.fuel.get(hares_types::FuelType::Gas) - RATED_CAPACITY_W / AFUE).abs() < 1e-6,
            "the fuel input divides the rated capacity by the scalar AFUE"
        );
    }

    #[test]
    fn gas_furnace_two_speed_mismatched_stage_counts_are_rejected() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.80,
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                number_of_speeds: 2,
                stage_heating_capacities_w: Some(vec![6_500.0, 10_000.0]),
                stage_heating_eirs: Some(vec![1.25]),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0))
            .expect_err("mismatched stage counts must be rejected");
        assert!(
            err.to_string().contains("stage counts must match"),
            "error must describe the mismatch; got: {err}"
        );
    }

    #[test]
    fn gas_furnace_speed_index_telemetry_present_after_step() {
        let cfg = gf_config(10_000.0, 0.80);
        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(
            eq.telemetry().get(tk::SPEED_INDEX).is_some(),
            "SPEED_INDEX must be present in gas furnace telemetry after a heating step"
        );
    }

    #[test]
    fn gas_furnace_speed_index_in_telemetry_fields() {
        use super::gas_furnace_telemetry_fields;
        let fields = gas_furnace_telemetry_fields();
        assert!(
            fields.iter().any(|f| f.name == tk::SPEED_INDEX),
            "gas_furnace_telemetry_fields must declare SPEED_INDEX"
        );
    }

    // ── Duct loss and main power telemetry ──────────────────────────────────

    /// ASHRAE 152: duct_loss_w = gross_capacity_w * (1 - dse).
    /// Gas furnace with DSE=0.8 and 10 kW capacity must report 2000 W duct loss.
    #[test]
    fn gas_furnace_duct_loss_uses_pre_dse_gross_capacity() {
        const CAP_W: f64 = 10_000.0;
        const DSE: f64 = 0.8;
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.80,
                capacity_w: CAP_W,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: DuctConfig {
                    dse_heat: Some(DSE),
                    ..DuctConfig::default()
                },
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let duct_loss_w = eq.telemetry().get(tk::DUCT_LOSS_W).unwrap();
        // gross_capacity_w = CAP_W * duty=1.0, duct_loss = CAP_W * (1 - 0.8) = 2000
        assert!(
            (duct_loss_w - CAP_W * (1.0 - DSE)).abs() < 1e-6,
            "duct_loss_w must be gross_capacity * (1 - dse) = {}, got {duct_loss_w}",
            CAP_W * (1.0 - DSE)
        );
    }

    fn static_attic_duct_config() -> DuctConfig {
        DuctConfig {
            duct_zone_id: Some(2),
            duct_zone_type: Some("attic_vented".to_string()),
            duct_house_volume_m3: Some(340.0),
            duct_supply_leakage_frac: Some(0.10),
            duct_return_leakage_frac: Some(0.06),
            duct_supply_area_m2: Some(9.29),
            duct_return_area_m2: Some(4.65),
            duct_supply_r_m2_k_w: Some(1.76),
            duct_return_r_m2_k_w: Some(1.76),
            ..DuctConfig::default()
        }
    }

    /// Tier-3 static ASHRAE 152 fallback receives the furnace's configured
    /// stage count and low-stage capacity instead of a hardcoded single speed.
    #[test]
    fn multi_stage_furnaces_pass_configured_stages_to_static_duct_split() {
        let environment = env(18.0);
        let ducts = static_attic_duct_config();

        let single_gas = EquipmentConfig::from_typed(
            "GF single".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: ducts.clone(),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut single_gas_eq = GasFurnace::new(single_gas.clone());
        single_gas_eq.init(&single_gas, &environment).unwrap();

        let staged_gas = EquipmentConfig::from_typed(
            "GF staged".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                capacity_w: 10_000.0,
                number_of_speeds: 2,
                stage_heating_capacities_w: Some(vec![4_000.0, 10_000.0]),
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: ducts.clone(),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut staged_gas_eq = GasFurnace::new(staged_gas.clone());
        staged_gas_eq.init(&staged_gas, &environment).unwrap();

        let low_ladder_gas = EquipmentConfig::from_typed(
            "GF low ladder".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                capacity_w: 10_000.0,
                number_of_speeds: 2,
                stage_heating_capacities_w: Some(vec![2_000.0, 10_000.0]),
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: ducts.clone(),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut low_ladder_gas_eq = GasFurnace::new(low_ladder_gas.clone());
        low_ladder_gas_eq
            .init(&low_ladder_gas, &environment)
            .unwrap();

        assert!(
            (single_gas_eq.hvac.effective_duct_dse() - staged_gas_eq.hvac.effective_duct_dse())
                .abs()
                > 1e-6,
            "a multi-stage gas furnace must resolve a multi-speed DSE: single {} vs staged {}",
            single_gas_eq.hvac.effective_duct_dse(),
            staged_gas_eq.hvac.effective_duct_dse()
        );
        assert!(
            (low_ladder_gas_eq.hvac.effective_duct_dse() - staged_gas_eq.hvac.effective_duct_dse())
                .abs()
                > 1e-6,
            "the configured low-stage capacity must feed the multi-speed DSE: 2 kW {} vs 4 kW {}",
            low_ladder_gas_eq.hvac.effective_duct_dse(),
            staged_gas_eq.hvac.effective_duct_dse()
        );

        let single_electric = EquipmentConfig::from_typed(
            "EF single".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts,
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut single_electric_eq = ElectricFurnace::new(single_electric.clone());
        single_electric_eq
            .init(&single_electric, &environment)
            .unwrap();

        let multi_speed_ducts = static_attic_duct_config();
        let multi_electric = EquipmentConfig::from_typed(
            "EF multi".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                capacity_w: 10_000.0,
                number_of_speeds: 2,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ducts: multi_speed_ducts,
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut multi_electric_eq = ElectricFurnace::new(multi_electric.clone());
        multi_electric_eq
            .init(&multi_electric, &environment)
            .unwrap();
        assert!(
            (single_electric_eq.hvac.effective_duct_dse()
                - multi_electric_eq.hvac.effective_duct_dse())
            .abs()
                > 1e-6,
            "a multi-speed electric furnace must resolve a multi-speed DSE: single {} vs multi {}",
            single_electric_eq.hvac.effective_duct_dse(),
            multi_electric_eq.hvac.effective_duct_dse()
        );
    }

    /// Gas furnace main_power = gas fuel input in kW.
    /// OCHRE HVAC.py:575: main_power = total_input - fan.
    #[test]
    fn gas_furnace_main_power_equals_fuel_input_in_w() {
        const CAP_W: f64 = 10_000.0;
        const AFUE: f64 = 0.80;
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: AFUE,
                capacity_w: CAP_W,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let main_w = eq.telemetry().get(tk::MAIN_POWER_KW).unwrap();
        let expected_fuel_w = CAP_W / AFUE;
        assert!(
            (main_w - expected_fuel_w).abs() < 1e-6,
            "gas furnace main_power_w must equal the fuel input in W ({expected_fuel_w}), got {main_w}"
        );
    }

    /// Furnace writes RUNTIME_FRACTION = duty_cycle when heating, 0 when off.
    #[test]
    fn gas_furnace_runtime_fraction_is_duty_cycle_when_heating() {
        let cfg = gf_config(10_000.0, 0.80);
        let mut eq = GasFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
        let duty = eq.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
        assert!(
            (rtf - duty).abs() < 1e-9,
            "runtime_fraction must match duty cycle ({duty}), got {rtf}"
        );
    }

    /// The transient ideal request is consumed by a successful step and is
    /// cleared on the early control-error exit, checkpoint restore, and the
    /// warm-up stochastic reset for both furnace variants.
    #[test]
    fn furnace_ideal_request_clears_on_step_error_restore_and_reset() {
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

        let electric_cfg = ef_config(8_000.0, 1.0);
        let mut electric = ElectricFurnace::new(electric_cfg.clone());
        electric.init(&electric_cfg, &environment).unwrap();
        assert_request_clears!(electric);

        let gas_cfg = gf_config(10_000.0, 0.8);
        let mut gas = GasFurnace::new(gas_cfg.clone());
        gas.init(&gas_cfg, &environment).unwrap();
        assert_request_clears!(gas);
    }

    /// Electric furnace main_power = total_input - fan (heating element only).
    /// OCHRE HVAC.py:575.
    #[test]
    fn electric_furnace_main_power_excludes_fan() {
        const CAP_W: f64 = 8_000.0;
        const EIR: f64 = 1.0;
        const FAN_W: f64 = 400.0;
        let cfg = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir: EIR,
                capacity_w: CAP_W,
                fan_power_w: Some(FAN_W),
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = ElectricFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let main_w = eq.telemetry().get(tk::MAIN_POWER_KW).unwrap();
        let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap();
        let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap();
        // main_power = electric_w - fan_w = (elements + fan) - fan = elements only
        let expected = electric_w - fan_w;
        assert!(
            (main_w - expected).abs() < 1e-9,
            "electric furnace main_power must equal electric_w - fan_w ({expected}), got {main_w}"
        );
        assert!(main_w > 0.0, "main_power must be positive during heating");
    }

    #[test]
    fn simple_heating_demand_response_uses_the_current_schedule_tier() {
        let cfg = ef_config(8_000.0, 1.0);
        let initial_env = env(18.0);
        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &initial_env).unwrap();
        eq.hvac.thermostat_fsm.static_setpoints.heating_c = 20.0;
        eq.hvac.thermostat_fsm.static_setpoints.cooling_c = 30.0;
        eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![20.0, 22.0]),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Moderate,
            duration_s: None,
        })
        .unwrap();

        assert_eq!(eq.update_control(&initial_env), OperatingMode::Heating);
        let mut next_env = initial_env;
        next_env.current_time += ChronoDuration::hours(1);
        next_env.zones[0].temperature_c = 20.5;
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&next_env);

        let state = eq.thermostat_setpoint_state().unwrap();
        assert_eq!(state.scheduled_heating_c, Some(22.0));
        assert_eq!(state.runtime_heating_c, Some(21.0));
        assert_eq!(
            mode,
            OperatingMode::Heating,
            "20.5 C remains below the current 21.0 C DR tier's 21.2 C release threshold"
        );
        assert!(
            (eq.hvac.runtime.duty_cycle - 0.625).abs() < 1e-12,
            "an arrived solver duty must survive the current DR tier's heating mode: \
             expected 0.625, got {}",
            eq.hvac.runtime.duty_cycle
        );
    }

    #[test]
    fn electric_furnace_can_accept_mode_override_and_demand_response() {
        let cfg = ef_config(8_000.0, 1.05);
        let eq = ElectricFurnace::new(cfg);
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
    fn gas_furnace_can_accept_mode_override_and_demand_response() {
        let cfg = gf_config(10_000.0, 0.80);
        let eq = GasFurnace::new(cfg);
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
    fn electric_furnace_mode_override_off_forces_off() {
        let cfg = ef_config(8_000.0, 1.05);
        let mut eq = ElectricFurnace::new(cfg.clone());
        let state = env(18.0);
        eq.init(&cfg, &state).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        let mode = eq.update_control(&state);
        assert_eq!(mode, OperatingMode::Off);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&state, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "ModeOverride Off must prevent furnace heating"
        );
    }

    #[test]
    fn gas_furnace_mode_override_off_forces_off() {
        let cfg = gf_config(10_000.0, 0.80);
        let mut eq = GasFurnace::new(cfg.clone());
        let state = env(18.0);
        eq.init(&cfg, &state).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        let mode = eq.update_control(&state);
        assert_eq!(mode, OperatingMode::Off);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&state, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "ModeOverride Off must prevent gas furnace heating"
        );
    }

    #[test]
    fn electric_furnace_demand_response_grid_emergency_forces_off() {
        let cfg = ef_config(8_000.0, 1.05);
        let mut eq = ElectricFurnace::new(cfg.clone());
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
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "GridEmergency must prevent furnace heating"
        );
    }

    /// Per-component reactive for the electric furnace: the resistance
    /// element is unity pf (Q ≡ 0), but the blower fan motor carries the
    /// FAN component (pf 0.87) — Q must equal fan·tan(acos(0.87)) alone.
    #[test]
    fn electric_furnace_reactive_power_is_fan_component_only() {
        let cfg = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                eir: 1.05,
                capacity_w: 8_000.0,
                fan_power_w: Some(300.0),
                zone_id: Some(1),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = ElectricFurnace::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );
        assert_eq!(eq.zip.pf, 1.0, "element class default pf (RESISTANCE)");
        assert_eq!(
            eq.fan_zip,
            crate::hvac::reactive::FAN_MOTOR_ZIP,
            "blower component uses the FAN motor ZIP"
        );

        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(ports.electrical.load_power_w > 0.0);
        let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
        assert!(fan_w > 0.0, "blower must run while heating");
        let q = ports.electrical.reactive_power_var;
        let expected = fan_w * 0.87_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-12,
            "Q must be the blower component only (element resistive): \
             q={q}, expected={expected}"
        );
        assert_eq!(eq.core_output().flows.reactive_power_var, Some(q));
        assert_eq!(eq.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(q));
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("validate_core_contract");
    }

    #[test]
    fn electric_furnace_real_power_follows_the_row() {
        let cfg_pf = ef_config(8_000.0, 1.05);
        let mut cfg_nopf = ef_config(8_000.0, 1.05);
        cfg_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let env_base = env(18.0);
        let mut eq_pf = ElectricFurnace::new(cfg_pf.clone());
        let mut eq_nopf = ElectricFurnace::new(cfg_nopf.clone());
        eq_pf.init(&cfg_pf, &env_base).unwrap();
        eq_nopf.init(&cfg_nopf, &env_base).unwrap();

        assert!(
            eq_pf
                .descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );

        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            let mut env_v = env(18.0);
            env_v.grid.voltage_pu = *v;
            let mut ports_pf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let mut ports_nopf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq_pf.update_control(&env_v);
            eq_nopf.update_control(&env_v);
            eq_pf
                .step(&env_v, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&env_v, Duration::from_secs(60), &mut ports_nopf)
                .unwrap();
            // The element's draw and delivered heat evaluate the unit row
            // (the resistance row) and the blower its own fan row, each at
            // the ACTUAL bus voltage: the bitwise identity at the reference
            // voltage, a measurably different draw off it (the two
            // components' rows differ, so the composite expectation is the
            // union of the per-row witnesses this file and baseboard.rs
            // pin precisely).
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
            assert_eq!(ports_nopf.electrical.reactive_power_var, 0.0);
        }
    }

    #[test]
    fn gas_furnace_reactive_power_blended_pf_and_channels_agree() {
        let config = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(100.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(config.clone());
        let env = env(18.0);
        eq.init(&config, &env).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );
        let pf = 0.87_f64;
        assert_eq!(eq.zip.pf, pf);

        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let p_w = ports.electrical.net_active_w();
        let q = ports.electrical.reactive_power_var;
        let expected = p_w * pf.acos().tan();
        assert!(
            (q - expected).abs() < 1e-6,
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

    #[test]
    fn gas_furnace_reactive_power_zero_when_off() {
        let config = EquipmentConfig::from_typed(
            "GF-off".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(100.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut eq = GasFurnace::new(config.clone());
        let env = env(25.0);
        eq.init(&config, &env).unwrap();

        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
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
    fn gas_furnace_blower_follows_the_fan_row_and_reactive_follows_pf() {
        let base_cfg = GasFurnaceConfig {
            design_airflow_m3_s: None,
            afue: 0.8,
            capacity_w: 10_000.0,
            fan_power_w: Some(100.0),
            zone_id: Some(1),
            ..GasFurnaceConfig::default()
        };
        let cfg_pf = EquipmentConfig::from_typed(
            "GF-PF".to_string(),
            "Gas Furnace".to_string(),
            base_cfg.clone(),
        )
        .unwrap();
        let mut cfg_nopf =
            EquipmentConfig::from_typed("GF-NOPF".to_string(), "Gas Furnace".to_string(), base_cfg)
                .unwrap();
        cfg_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let env_base = env(18.0);
        let mut eq_pf = GasFurnace::new(cfg_pf.clone());
        let mut eq_nopf = GasFurnace::new(cfg_nopf.clone());
        eq_pf.init(&cfg_pf, &env_base).unwrap();
        eq_nopf.init(&cfg_nopf, &env_base).unwrap();

        assert!(
            eq_pf
                .descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );

        let mut any_reactive = false;
        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            let mut env_v = env(18.0);
            env_v.grid.voltage_pu = *v;
            let mut ports_pf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let mut ports_nopf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq_pf.update_control(&env_v);
            eq_nopf.update_control(&env_v);
            eq_pf
                .step(&env_v, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&env_v, Duration::from_secs(60), &mut ports_nopf)
                .unwrap();
            // The blower's draw evaluates the unit row (the fan-motor row)
            // at the ACTUAL bus voltage: the bitwise identity at the
            // reference voltage, the row's multiplier off it.
            if *v == 1.0 {
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): at the reference voltage the twins must agree bitwise"
                );
            } else {
                let multiplier = hares_physics::zip::zip_defaults_for_class("Gas Furnace")
                    .expect("row")
                    .deep_sag_real_multiplier(*v, true);
                let expected = ports_nopf.electrical.load_power_w * multiplier;
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    expected.to_bits(),
                    "step {i} (v={v}): the blower must draw {expected} W (the row's deep-sag form)"
                );
            }
            if ports_pf.electrical.reactive_power_var != 0.0 {
                any_reactive = true;
            }
            assert_eq!(ports_nopf.electrical.reactive_power_var, 0.0);
        }
        assert!(any_reactive, "the pf 0.87 twin must produce reactive power");
    }

    /// A gas furnace carries its configured combustion fuel onto its
    /// descriptor, its fuel port, and its `CoreOutput`, and restores the
    /// same fuel from a checkpoint.
    #[test]
    fn gas_furnace_carries_configured_combustion_fuel() {
        let cfg = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue: 0.8,
                capacity_w: 10_000.0,
                fan_power_w: Some(0.0),
                fuel_type: FuelType::Propane,
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let env = env(18.0);
        let mut eq = GasFurnace::new(cfg.clone());
        assert_eq!(
            eq.descriptor().fuel,
            FuelType::Propane,
            "construction exposes the configured fuel before initialization"
        );
        eq.init(&cfg, &env).unwrap();
        assert_eq!(eq.descriptor().fuel, FuelType::Propane);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.fuel.get(FuelType::Propane) > 0.0,
            "the burner's fuel port carries the configured propane"
        );
        assert_eq!(
            ports.fuel.get(FuelType::Gas),
            0.0,
            "the burner must not report gas when it burns propane"
        );
        assert_eq!(
            eq.core_output()
                .flows
                .fuel_w
                .expect("a firing furnace publishes a fuel flow")
                .fuel_type,
            FuelType::Propane
        );

        let state = eq.save_state().unwrap();
        let mut restored = GasFurnace::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(restored.descriptor().fuel, FuelType::Propane);
        assert_eq!(
            restored
                .core_output()
                .flows
                .fuel_w
                .expect("the restored output carries a fuel flow")
                .fuel_type,
            FuelType::Propane,
            "a checkpoint restore keeps the configured combustion fuel"
        );
    }

    /// The combustion config refuses the electric and no-fuel variants at
    /// init, naming the rejected fuel.
    #[test]
    fn gas_furnace_rejects_electric_and_no_fuel() {
        for fuel in [FuelType::Electric, FuelType::None] {
            let cfg = EquipmentConfig::from_typed(
                "GF".to_string(),
                "Gas Furnace".to_string(),
                GasFurnaceConfig {
                    design_airflow_m3_s: None,
                    afue: 0.8,
                    capacity_w: 10_000.0,
                    fuel_type: fuel,
                    zone_id: Some(1),
                    ..GasFurnaceConfig::default()
                },
            )
            .unwrap();
            let mut eq = GasFurnace::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(18.0))
                .expect_err("a non-combustion fuel is rejected at init");
            assert!(err.to_string().contains("fuel_type"), "{err}");
            assert!(err.to_string().contains(&format!("{fuel:?}")), "{err}");
        }
    }

    /// Both furnace types reject a negative absolute `fan_power_w` at init so
    /// a malformed blower power can never remove zone heat or credit electric
    /// consumption, while preserving `0.0` (no blower).
    #[test]
    fn furnaces_reject_negative_absolute_fan_power_and_preserve_zero() {
        let test_env = env(18.0);

        let neg_gas = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                capacity_w: 10_000.0,
                afue: 0.80,
                fan_power_w: Some(-100.0),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut gas_furnace = GasFurnace::new(neg_gas.clone());
        let err = gas_furnace
            .init(&neg_gas, &test_env)
            .expect_err("a negative absolute fan_power_w must fail gas furnace init");
        assert!(err.to_string().contains("fan_power_w"), "{err}");

        let neg_electric = EquipmentConfig::from_typed(
            "EF".to_string(),
            "Electric Furnace".to_string(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                capacity_w: 10_000.0,
                eir: 1.0,
                fan_power_w: Some(-100.0),
                ..ElectricFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut electric_furnace = ElectricFurnace::new(neg_electric.clone());
        let err = electric_furnace
            .init(&neg_electric, &test_env)
            .expect_err("a negative absolute fan_power_w must fail electric furnace init");
        assert!(err.to_string().contains("fan_power_w"), "{err}");

        let zero_gas = EquipmentConfig::from_typed(
            "GF0".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                capacity_w: 10_000.0,
                afue: 0.80,
                fan_power_w: Some(0.0),
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let mut zero_furnace = GasFurnace::new(zero_gas.clone());
        zero_furnace
            .init(&zero_gas, &test_env)
            .expect("zero fan_power_w must remain valid");
        zero_furnace.update_control(&test_env);
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        zero_furnace
            .step(&test_env, Duration::from_secs(60), &mut ports)
            .expect("zero fan_power_w furnace steps");
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert!(ports.thermal[0].sensible_gain_w > 0.0);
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

    /// Preparation resolves the current-step schedule setpoints the solver's
    /// pre-dispatch `ideal_target()` reads, exactly once per timestep, and the
    /// committing pass consumes them without a second read.
    #[test]
    fn electric_furnace_prepare_control_resolves_the_schedule_once_for_the_ideal_target() {
        let cfg = ef_config(10_000.0, 1.0);
        let mut e = env(18.0);
        e.time_res = ChronoDuration::seconds(900);
        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });

        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "preparation reads the schedule once"
        );
        let (zone, setpoint) = eq.ideal_target().expect("ideal mode resolves a target");
        assert_eq!(zone, ZoneId(1));
        assert!(
            (setpoint - 21.0).abs() < 1e-12,
            "the solver reads the setpoint preparation resolved, got {setpoint}"
        );

        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "a repeated preparation at the same timestep must not re-read the schedule"
        );

        assert_eq!(eq.update_control(&e), OperatingMode::Heating);
        assert_eq!(
            shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "the committing pass consumes the prepared schedule without reading it again"
        );
    }

    /// Preparation shares the committing pass's decision without counting the
    /// cross-tier collision: the pair is counted once per step, not once per
    /// control pass.
    #[test]
    fn electric_furnace_prepare_control_defers_the_cross_tier_collision_to_the_commit() {
        let cfg = ef_config(10_000.0, 1.0);
        let e = env(23.5);
        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // An inverted schedule pair: the runtime collision the init's
        // static check cannot see.
        eq.hvac.thermostat_fsm.schedule_setpoints = Some(crate::hvac::ScheduleSetpoints {
            heating_c: Some(24.5),
            cooling_c: Some(24.0),
            ..Default::default()
        });

        eq.prepare_control(&e);
        eq.prepare_control(&e);
        assert_eq!(
            eq.hvac.thermostat_fsm.cross_tier_deadband_events, 0,
            "preparation must not count the cross-tier collision"
        );

        eq.update_control(&e);
        assert_eq!(
            eq.hvac.thermostat_fsm.cross_tier_deadband_events, 1,
            "the committing pass counts the collision exactly once"
        );
    }

    /// Preparation skips the schedule read on every branch the committing
    /// pass forces off: a de-energized bus, an unavailable heating period, a
    /// forced mode override, a `GridEmergency` shed, and the safety cutoff.
    /// Preparation leaves a broken source unread, while the committing
    /// shortcut resolves the current schedule tier once (parking the read
    /// error for `step()`).
    #[test]
    fn electric_furnace_prepare_control_skips_schedule_reads_on_every_early_exit() {
        let normal = env(18.0);
        let mut outage = normal.clone();
        outage.grid.main_energized_fraction = 0.0;
        let mut unavailable = normal.clone();
        unavailable.unavailable_periods.no_space_heating = true;
        let safety_cutoff = env(36.0);

        let cases = [
            ("outage", outage, None, OperatingMode::Off),
            (
                "unavailable heating period",
                unavailable,
                None,
                OperatingMode::Off,
            ),
            (
                "forced off",
                normal.clone(),
                Some(ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                }),
                OperatingMode::Off,
            ),
            (
                "forced heat",
                normal.clone(),
                Some(ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                }),
                OperatingMode::Heating,
            ),
            (
                "load shed",
                normal.clone(),
                Some(ControlSignal::DemandResponse {
                    level: DRLevel::GridEmergency,
                    duration_s: Some(900.0),
                }),
                OperatingMode::Off,
            ),
            ("safety cutoff", safety_cutoff, None, OperatingMode::Off),
        ];

        for (label, early_env, signal, expected_mode) in cases {
            let cfg = ef_config(10_000.0, 1.0);
            let mut eq = ElectricFurnace::new(cfg.clone());
            eq.init(&cfg, &normal).unwrap();
            eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
                data: std::sync::Arc::from(Vec::<f64>::new()),
                cursor: 0,
                boundary: BoundaryPolicy::Error,
            });
            if let Some(signal) = signal {
                eq.apply_control(&signal).unwrap();
            }

            eq.prepare_control(&early_env);
            assert!(
                !eq.hvac.has_control_error(),
                "{label}: preparation must not read the broken schedule while off"
            );
            assert_eq!(
                shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
                0,
                "{label}: preparation must leave the schedule source unread"
            );
            assert_eq!(
                eq.update_control(&early_env),
                expected_mode,
                "{label}: the committing pass lands on the branch's mode"
            );
            assert!(
                eq.hvac.has_control_error(),
                "{label}: the committing shortcut resolves the current schedule tier and parks its read error for step()"
            );
            assert_eq!(
                shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
                0,
                "{label}: an empty source cursor does not advance on read error"
            );
        }
    }

    /// A schedule read error in preparation fails the committing pass closed:
    /// it returns Off without re-reading the schedule or moving the FSM, and
    /// `step()` surfaces the parked error.
    #[test]
    fn electric_furnace_control_error_in_prepare_control_fails_the_commit_closed() {
        let cfg = ef_config(10_000.0, 1.0);
        let e = env(18.0);
        let mut eq = ElectricFurnace::new(cfg.clone());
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
        assert_eq!(
            shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "preparation reads the heating source once"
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

    /// Both furnace types route `Equipment::prepare_control` through the
    /// shared heating preparation: each resolves its schedule pair through
    /// trait dispatch.
    #[test]
    fn gas_furnace_prepare_control_resolves_the_schedule_through_trait_dispatch() {
        let cfg = gf_config(10_000.0, 0.8);
        let mut e = env(18.0);
        e.time_res = ChronoDuration::seconds(900);
        let mut eq = GasFurnace::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });

        Equipment::prepare_control(&mut eq, &e);
        assert_eq!(
            shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "GasFurnace must route prepare_control through the shared heating preparation"
        );
        assert_eq!(eq.ideal_target().map(|(_, sp)| sp), Some(21.0));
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
        assert_forced_off_clears!("electric", ElectricFurnace::new, ef_config(10_000.0, 1.0));
        assert_forced_off_clears!("gas", GasFurnace::new, gf_config(10_000.0, 0.8));
    }

    /// Restoring a checkpoint replaces the run's transient control state, so
    /// an unconsumed preparation error from the replaced run must not force
    /// the restored unit off.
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
        assert_restore_drops_error!("electric", ElectricFurnace::new, ef_config(10_000.0, 1.0));
        assert_restore_drops_error!("gas", GasFurnace::new, gf_config(10_000.0, 0.8));
    }

    fn fan_power_after_heating_step<E: Equipment>(
        mut equipment: E,
        config: &EquipmentConfig,
        environment: &EnvironmentState,
    ) -> f64 {
        equipment.init(config, environment).expect("furnace inits");
        assert_eq!(
            equipment.update_control(environment),
            OperatingMode::Heating
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        equipment
            .step(environment, Duration::from_secs(60), &mut ports)
            .expect("furnace steps");
        equipment.telemetry().get(tk::FAN_KW).unwrap()
    }

    #[test]
    fn gas_furnace_design_airflow_covers_rated_and_stage_capacities() {
        let environment = env(18.0);
        let typed = GasFurnaceConfig {
            capacity_w: 8_000.0,
            number_of_speeds: 2,
            stage_heating_capacities_w: Some(vec![4_000.0, 10_000.0]),
            stage_heating_eirs: Some(vec![1.25, 1.25]),
            fan_power_w: Some(400.0),
            ..gf_config(8_000.0, 0.8)
                .typed::<GasFurnaceConfig>()
                .expect("gas furnace config deserializes")
        };
        let config = EquipmentConfig::from_typed(
            "GF-STAGED".to_string(),
            "Gas Furnace".to_string(),
            typed.clone(),
        )
        .unwrap();
        let fan_w =
            fan_power_after_heating_step(GasFurnace::new(config.clone()), &config, &environment);
        assert!(
            (fan_w - 400.0 * 0.8_f64.powi(3)).abs() < 1e-6,
            "400 W at 80% of the 10 kW top-stage design airflow must become 204.8 W, got {fan_w} W"
        );

        let below_stage = GasFurnaceConfig {
            design_airflow_m3_s: Some(9_000.0 * crate::hvac::AIRFLOW_HEATING_M3_S_PER_W),
            ..typed
        };
        let config = EquipmentConfig::from_typed(
            "GF-STAGED-BAD".to_string(),
            "Gas Furnace".to_string(),
            below_stage,
        )
        .unwrap();
        let mut furnace = GasFurnace::new(config.clone());
        let err = furnace
            .init(&config, &environment)
            .expect_err("design airflow below the top primary stage must fail closed");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");
    }

    #[test]
    fn staged_gas_furnace_normalizes_absolute_fan_power_to_own_max_stage_airflow() {
        let environment = env(18.0);
        let typed = GasFurnaceConfig {
            capacity_w: 8_000.0,
            number_of_speeds: 2,
            stage_heating_capacities_w: Some(vec![4_000.0, 10_000.0]),
            stage_heating_eirs: Some(vec![1.25, 1.25]),
            fan_power_w: Some(400.0),
            ..gf_config(8_000.0, 0.8)
                .typed::<GasFurnaceConfig>()
                .expect("gas furnace config deserializes")
        };
        let config = EquipmentConfig::from_typed(
            "GF-STAGED-NORM".to_string(),
            "Gas Furnace".to_string(),
            typed,
        )
        .unwrap();
        let mut furnace = GasFurnace::new(config.clone());
        furnace.init(&config, &environment).unwrap();

        let own_max_airflow_m3_s = 10_000.0 * crate::hvac::AIRFLOW_HEATING_M3_S_PER_W;
        let design_fan_w = furnace.hvac.fan_power_w(own_max_airflow_m3_s);
        assert!(
            (design_fan_w - 400.0).abs() < 1e-9,
            "absolute fan_power_w must equal 400 W at own-maximum stage design airflow: got {design_fan_w} W"
        );
        let rated_fan_w = fan_power_after_heating_step(furnace, &config, &environment);
        let expected_rated_w = 400.0 * 0.8_f64.powi(3);
        assert!(
            (rated_fan_w - expected_rated_w).abs() < 1e-6,
            "8 kW rated airflow at 80% of 10 kW design airflow must follow the cubic law ({expected_rated_w} W): got {rated_fan_w} W"
        );
    }

    #[test]
    fn absolute_fan_power_follows_the_cubic_law_above_own_design_airflow() {
        let environment = env(18.0);
        let own_max = 10_000.0 * crate::hvac::AIRFLOW_HEATING_M3_S_PER_W;
        let gas_typed = GasFurnaceConfig {
            design_airflow_m3_s: Some(2.0 * own_max),
            fan_power_w: Some(400.0),
            ..gf_config(10_000.0, 0.8)
                .typed::<GasFurnaceConfig>()
                .expect("gas furnace config deserializes")
        };
        let gas_config = EquipmentConfig::from_typed(
            "GF-SHARED".to_string(),
            "Gas Furnace".to_string(),
            gas_typed,
        )
        .unwrap();
        let fan_w = fan_power_after_heating_step(
            GasFurnace::new(gas_config.clone()),
            &gas_config,
            &environment,
        );
        assert!(
            (fan_w - 100.0).abs() < 1e-6,
            "400 W at own airflow must become 100 W against twice that design airflow, got {fan_w} W"
        );

        let electric_typed = ElectricFurnaceConfig {
            design_airflow_m3_s: Some(2.0 * own_max),
            fan_power_w: Some(400.0),
            ..ef_config(10_000.0, 1.0)
                .typed::<ElectricFurnaceConfig>()
                .expect("electric furnace config deserializes")
        };
        let electric_config = EquipmentConfig::from_typed(
            "EF-SHARED".to_string(),
            "Electric Furnace".to_string(),
            electric_typed,
        )
        .unwrap();
        let fan_w = fan_power_after_heating_step(
            ElectricFurnace::new(electric_config.clone()),
            &electric_config,
            &environment,
        );
        assert!(
            (fan_w - 100.0).abs() < 1e-6,
            "400 W at own airflow must become 100 W against twice that design airflow, got {fan_w} W"
        );
    }

    #[test]
    fn furnace_design_airflow_defaults_to_own_max_and_rejects_invalid_explicit_values() {
        let expected_own_max = 10_000.0 * crate::hvac::AIRFLOW_HEATING_M3_S_PER_W;
        let environment = env(18.0);

        let ef_cfg = ef_config(10_000.0, 1.0);
        let mut ef = ElectricFurnace::new(ef_cfg.clone());
        ef.init(&ef_cfg, &environment)
            .expect("electric furnace inits");
        assert!(
            (ef.hvac.config.design_airflow_m3_s - expected_own_max).abs() < 1e-15,
            "an absent design airflow must default to own max: expected {expected_own_max},              got {}",
            ef.hvac.config.design_airflow_m3_s
        );
        let gf_cfg = gf_config(10_000.0, 0.8);
        let mut gf = GasFurnace::new(gf_cfg.clone());
        gf.init(&gf_cfg, &environment).expect("gas furnace inits");
        assert!(
            (gf.hvac.config.design_airflow_m3_s - expected_own_max).abs() < 1e-15,
            "the gas furnace's absent design airflow must default to own max"
        );

        for bad in [0.0, -0.5, expected_own_max * 0.5] {
            let mut typed = ef_cfg
                .typed::<ElectricFurnaceConfig>()
                .expect("electric furnace config deserializes");
            typed.design_airflow_m3_s = Some(bad);
            let cfg = EquipmentConfig::from_typed(
                "EF-BAD".to_string(),
                "Electric Furnace".to_string(),
                typed,
            )
            .expect("finite invalid values deserialize");
            let mut eq = ElectricFurnace::new(cfg.clone());
            let err = eq
                .init(&cfg, &environment)
                .expect_err("an invalid electric furnace design airflow must fail closed");
            assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");

            let mut typed = gf_cfg
                .typed::<GasFurnaceConfig>()
                .expect("gas furnace config deserializes");
            typed.design_airflow_m3_s = Some(bad);
            let cfg =
                EquipmentConfig::from_typed("GF-BAD".to_string(), "Gas Furnace".to_string(), typed)
                    .expect("finite invalid values deserialize");
            let mut eq = GasFurnace::new(cfg.clone());
            let err = eq
                .init(&cfg, &environment)
                .expect_err("an invalid gas furnace design airflow must fail closed");
            assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");
        }

        let mut gas_typed = GasFurnaceConfig {
            design_airflow_m3_s: Some(f64::NAN),
            ..GasFurnaceConfig::default()
        };
        let err = gas_typed
            .validate()
            .expect_err("a non-finite gas furnace design airflow must fail validation");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");
        gas_typed.design_airflow_m3_s = Some(f64::INFINITY);
        let err = gas_typed
            .validate()
            .expect_err("an infinite gas furnace design airflow must fail validation");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");

        let mut typed = ef_cfg
            .typed::<ElectricFurnaceConfig>()
            .expect("electric furnace config deserializes");
        typed.design_airflow_m3_s = Some(f64::INFINITY);
        let err = typed
            .validate()
            .expect_err("a non-finite electric furnace design airflow must fail validation");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");

        let explicit = expected_own_max * 1.5;
        let mut typed = gf_cfg
            .typed::<GasFurnaceConfig>()
            .expect("gas furnace config deserializes");
        typed.design_airflow_m3_s = Some(explicit);
        let cfg = EquipmentConfig::from_typed(
            "GF-EXPLICIT".to_string(),
            "Gas Furnace".to_string(),
            typed,
        )
        .unwrap();
        let mut gf = GasFurnace::new(cfg.clone());
        gf.init(&cfg, &environment)
            .expect("an explicit design airflow above own max is accepted");
        assert_eq!(gf.hvac.config.design_airflow_m3_s, explicit);
    }

    fn step_furnace(eq: &mut dyn Equipment, env: &EnvironmentState, secs: u64) {
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(env, Duration::from_secs(secs), &mut ports).unwrap();
    }

    #[test]
    fn checkpoint_version_is_pinned_at_six() {
        assert_eq!(FURNACE_CHECKPOINT_VERSION, 6);
        assert_eq!(<ElectricFurnace as Equipment>::checkpoint_version(), 6);
        assert_eq!(<GasFurnace as Equipment>::checkpoint_version(), 6);
    }

    #[test]
    fn checkpoint_gate_refuses_the_previous_furnace_version_blob() {
        let cfg = ef_config(10_000.0, 1.0);
        let environment = env(18.0);
        let mut source = ElectricFurnace::new(cfg.clone());
        source.init(&cfg, &environment).unwrap();
        let mut blob = source.save_state().unwrap();
        let previous = FURNACE_CHECKPOINT_VERSION - 1;
        assert_eq!(previous, 5, "the rejected prior furnace blob is v5");
        blob[..4].copy_from_slice(&previous.to_le_bytes());
        let mut restored = ElectricFurnace::new(cfg.clone());
        restored.init(&cfg, &environment).unwrap();
        let err = restored
            .load_state(&blob)
            .expect_err("a v5 furnace blob must be refused by the version gate");
        let msg = err.to_string();
        assert!(
            msg.contains("ElectricFurnace")
                && msg.contains(&format!("blob={previous}"))
                && msg.contains(&format!("expected={FURNACE_CHECKPOINT_VERSION}")),
            "the refusal must name the equipment and both versions; got: {msg}"
        );
        assert!(
            !msg.contains("postcard") && !msg.contains("deserialization failed"),
            "the refusal must come from the version gate, not a postcard decode; got: {msg}"
        );
    }

    fn corrupt_furnace_checkpoint(
        source: &ElectricFurnace,
        valid: &[u8],
        mutate: impl FnOnce(&mut FurnaceState),
    ) -> Vec<u8> {
        let mut state: FurnaceState = load_versioned(
            valid,
            FURNACE_CHECKPOINT_VERSION,
            "Electric Furnace",
            source.descriptor().id,
        )
        .unwrap();
        mutate(&mut state);
        try_save_versioned(&state, FURNACE_CHECKPOINT_VERSION, "Furnace").unwrap()
    }

    #[test]
    fn corrupt_checkpoint_is_rejected_without_mutating_state() {
        let source_cfg = ef_config(10_000.0, 1.0);
        let env = env(18.0);
        let mut source = ElectricFurnace::new(source_cfg.clone());
        source.init(&source_cfg, &env).unwrap();
        let valid = source.save_state().unwrap();

        let corrupt = vec![
            (
                "configured band out of range",
                corrupt_furnace_checkpoint(&source, &valid, |state| {
                    state.controller =
                        HvacControllerSnapshot::new(state.controller.metadata(), 0.0);
                    state.thermostat_hysteresis_c = 0.0;
                }),
            ),
            (
                "runtime event band out of range",
                corrupt_furnace_checkpoint(&source, &valid, |state| {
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
                corrupt_furnace_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = None;
                    state.thermostat_hysteresis_c = 1.5;
                }),
            ),
            (
                "non-finite demand-response duration",
                corrupt_furnace_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(f64::NAN);
                }),
            ),
            (
                "non-positive demand-response duration",
                corrupt_furnace_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(0.0);
                }),
            ),
            (
                "negative duct conductance in the duct snapshot",
                corrupt_furnace_checkpoint(&source, &valid, |state| {
                    let mut snapshot = source.hvac.duct_snapshot();
                    snapshot.config.duct_supply_ua_w_k = Some(-1.0);
                    state.duct = Some(snapshot);
                }),
            ),
            (
                "static duct shares exceed gross output in the duct snapshot",
                corrupt_furnace_checkpoint(&source, &valid, |state| {
                    let mut snapshot = source.hvac.duct_snapshot();
                    snapshot.distribution =
                        super::super::duct_distribution::DuctDistributionStateSnapshot::Static {
                            served_fraction: 0.8,
                            duct_loss_fraction: 0.5,
                        };
                    state.duct = Some(snapshot);
                }),
            ),
        ];

        let registry = EquipmentRegistry::new();
        for (kind, cfg) in [
            ("Electric Furnace", ef_config(10_000.0, 1.0)),
            ("Gas Furnace", gf_config(10_000.0, 0.8)),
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
            step_furnace(target.as_mut(), &env, 30);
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

    fn dynamic_ducted_furnace_config(class: &str, capacity_w: f64) -> EquipmentConfig {
        let ducts = DuctConfig {
            duct_zone_id: Some(2),
            duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
            duct_house_volume_m3: Some(500.0),
            duct_supply_leakage_frac: Some(0.05),
            duct_return_leakage_frac: Some(0.03),
            duct_supply_ua_w_k: Some(20.0),
            duct_return_ua_w_k: Some(10.0),
            duct_supply_area_m2: Some(20.0),
            duct_return_area_m2: Some(10.0),
            duct_supply_r_m2_k_w: Some(1.0),
            duct_return_r_m2_k_w: Some(1.0),
            ..DuctConfig::default()
        };
        match class {
            "Gas Furnace" => EquipmentConfig::from_typed(
                "GF dynamic".to_string(),
                "Gas Furnace".to_string(),
                GasFurnaceConfig {
                    design_airflow_m3_s: None,
                    afue: 0.8,
                    capacity_w,
                    fan_power_w: Some(300.0),
                    zone_id: Some(1),
                    ducts,
                    ..GasFurnaceConfig::default()
                },
            )
            .unwrap(),
            "Electric Furnace" => EquipmentConfig::from_typed(
                "EF dynamic".to_string(),
                "Electric Furnace".to_string(),
                ElectricFurnaceConfig {
                    design_airflow_m3_s: None,
                    eir: 1.0,
                    capacity_w,
                    fan_power_w: Some(300.0),
                    zone_id: Some(1),
                    ducts,
                    ..ElectricFurnaceConfig::default()
                },
            )
            .unwrap(),
            other => panic!("no dynamic furnace config for {other}"),
        }
    }

    fn dynamic_env(zone_temp_c: f64) -> EnvironmentState {
        let mut state = env(zone_temp_c);
        state.weather.outdoor_temp_c = -5.0;
        state.zones.push(ZoneState {
            id: ZoneId(2),
            temperature_c: 5.0,
            humidity_ratio: 0.004,
            volume_m3: 80.0,
        });
        state
    }

    fn balanced_duct_context() -> hares_physics::duct_model::DuctStepContext {
        hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.03,
            mechanical_supply_m3_s: 0.02,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        }
    }

    #[test]
    fn dynamic_furnace_forward_inverse_round_trip_closes_served_load() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let environment = dynamic_env(18.0);
            let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            eq.init(&cfg, &environment).unwrap();
            eq.set_duct_step_context(balanced_duct_context());
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 4_000.0,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&environment);
            assert!(
                eq.ideal_capacity_has_delivery(&environment, 20.0, 4_000.0),
                "{class}"
            );
            assert!(
                eq.preview_hvac_call(&environment),
                "{class}: a deliverable dynamic call must remain visible to the interlock"
            );
            let empty = PortSlots::from_declarations(eq.ports());
            let mut ports = empty.clone();
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            let served =
                ports.thermal[0].sensible_for_category(hares_types::ThermalCategory::HvacHeating);
            let duct =
                ports.thermal[1].sensible_for_category(hares_types::ThermalCategory::DuctLoss);
            assert!(
                (served - 4_000.0).abs() < 1e-4,
                "{class}: served {served} must close 4000 W"
            );
            assert!(
                duct != 0.0,
                "{class}: physical duct-zone gain must be deposited"
            );
            let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
            assert!(
                (thermal
                    - (served
                        + ports.thermal[0]
                            .latent_for_category(hares_types::ThermalCategory::HvacHeating)))
                .abs()
                    < 1e-6
            );
            let duct_loss = eq.telemetry().get(tk::DUCT_LOSS_W).unwrap();
            assert!(duct_loss > 0.0, "{class}: duct loss telemetry {duct_loss}");
            let infiltration = eq.telemetry().get(tk::DUCT_INFILTRATION_W).unwrap();
            assert!(
                infiltration.is_finite(),
                "{class}: infiltration telemetry finite"
            );
            hares_types::validate_port_core_thermal_consistency(
                eq.descriptor(),
                eq.core_output(),
                &empty,
                &ports,
                None,
            )
            .unwrap();
        }
    }

    #[test]
    fn dynamic_furnace_saturates_at_the_reachable_delivery_peak() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let base = dynamic_ducted_furnace_config(class, 5_000.0);
            let cfg = match class {
                "Gas Furnace" => {
                    let mut typed = base.typed::<GasFurnaceConfig>().unwrap();
                    typed.fan_power_w = Some(0.0);
                    typed.ducts.duct_supply_leakage_frac = Some(0.32);
                    typed.ducts.duct_return_leakage_frac = Some(0.02);
                    EquipmentConfig::from_typed(
                        "peak-limited gas furnace".to_string(),
                        class.to_string(),
                        typed,
                    )
                    .unwrap()
                }
                "Electric Furnace" => {
                    let mut typed = base.typed::<ElectricFurnaceConfig>().unwrap();
                    typed.fan_power_w = Some(0.0);
                    typed.ducts.duct_supply_leakage_frac = Some(0.32);
                    typed.ducts.duct_return_leakage_frac = Some(0.02);
                    EquipmentConfig::from_typed(
                        "peak-limited electric furnace".to_string(),
                        class.to_string(),
                        typed,
                    )
                    .unwrap()
                }
                other => panic!("no peak-limited fixture for {other}"),
            };
            let mut environment = dynamic_env(20.0);
            environment.weather.outdoor_temp_c = -25.0;
            environment.zones[1].temperature_c = 5.0;
            let context = hares_physics::duct_model::DuctStepContext {
                raw_infiltration_m3_s: 0.05,
                mechanical_supply_m3_s: 0.0,
                mechanical_exhaust_m3_s: 0.0,
                mechanical_direction:
                    hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
            };
            let stage = hares_physics::duct_model::DuctStage {
                mass_flow_kg_s: 5_000.0
                    * super::super::hvac_core::AIRFLOW_HEATING_M3_S_PER_W
                    * super::super::duct_distribution::STANDARD_AIR_DENSITY_KG_M3,
                supply_ua_w_k: 20.0,
                return_ua_w_k: 10.0,
                supply_leakage_frac: 0.32,
                return_leakage_frac: 0.02,
                interzone_mixing_kg_s: 0.0,
            }
            .prepare()
            .unwrap();
            let conditions = hares_physics::duct_model::DuctConditions {
                zone_temp_c: 20.0,
                zone_humidity_ratio: environment.zones[0].humidity_ratio,
                duct_zone_temp_c: 5.0,
                duct_zone_humidity_ratio: environment.zones[1].humidity_ratio,
                outdoor_temp_c: -25.0,
                outdoor_humidity_ratio: environment.weather.outdoor_humidity_ratio,
                outdoor_air_density_kg_m3: hares_physics::air_properties::moist_air_density_kg_m3(
                    environment.weather.pressure_pa(),
                    -25.0,
                    environment.weather.outdoor_humidity_ratio,
                ),
            };
            let model = hares_physics::duct_model::LinearAirstreamModel {
                full_on_sensible_w: 5_000.0,
                full_on_latent_w: 0.0,
            };
            let unreachable = stage
                .invert_ideal(&conditions, &context, &model, 1_000_000.0, &[])
                .unwrap();
            assert!(unreachable.solution.is_none());
            let full = stage
                .forward(
                    &conditions,
                    Some(&context),
                    &hares_physics::duct_model::DuctOperation {
                        part_load_ratio: 1.0,
                        runtime_fraction: 1.0,
                        airstream_sensible_w: 5_000.0,
                        airstream_latent_w: 0.0,
                        on_cycle_sensible_w: 5_000.0,
                    },
                )
                .unwrap();
            assert!(
                unreachable.best_delivery_w > full.served_sensible_w + 1.0,
                "{class}: the fixture must peak above full-runtime delivery"
            );
            let peak = stage
                .invert_ideal(
                    &conditions,
                    &context,
                    &model,
                    unreachable.best_delivery_w,
                    &[],
                )
                .unwrap()
                .solution
                .expect("the reachable peak must invert");
            let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            eq.init(&cfg, &environment).unwrap();
            eq.set_duct_step_context(context);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: unreachable.best_delivery_w + 1.0,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&environment);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            let served =
                ports.thermal[0].sensible_for_category(hares_types::ThermalCategory::HvacHeating);
            assert!(
                (served - peak.forward.served_sensible_w).abs() < 1e-4,
                "{class}: served {served} W must saturate at the reachable peak {} W, not full-runtime {} W (PLR {})",
                peak.forward.served_sensible_w,
                full.served_sensible_w,
                eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap()
            );
        }
    }

    #[test]
    fn dynamic_furnace_steady_steps_allocate_nothing() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let environment = dynamic_env(18.0);
            let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            eq.init(&cfg, &environment).unwrap();
            eq.set_duct_step_context(balanced_duct_context());
            let mut ports = PortSlots::from_declarations(eq.ports());
            for _ in 0..2 {
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 4_000.0,
                    degraded: false,
                })
                .unwrap();
                eq.update_control(&environment);
                eq.step(&environment, Duration::from_secs(60), &mut ports)
                    .unwrap();
                ports.zero();
            }

            let before = hares_types::alloc_count::thread_allocations()
                .expect("this crate's test build installs the counting allocator");
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 4_000.0,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&environment);
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            let after = hares_types::alloc_count::thread_allocations()
                .expect("this crate's test build installs the counting allocator");
            assert_eq!(after - before, 0, "{class}: steady dynamic step");
        }
    }

    #[test]
    fn dynamic_furnace_unknown_direction_fallback_closes_served_load() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let environment = dynamic_env(18.0);
            let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            eq.init(&cfg, &environment).unwrap();
            eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
                raw_infiltration_m3_s: 0.03,
                mechanical_supply_m3_s: 0.0,
                mechanical_exhaust_m3_s: 0.0,
                mechanical_direction:
                    hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
            });
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 4_000.0,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&environment);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();

            let served =
                ports.thermal[0].sensible_for_category(hares_types::ThermalCategory::HvacHeating);
            assert!(
                (served - 4_000.0).abs() < 1e-6,
                "{class}: static fallback served {served} W instead of the requested 4000 W"
            );
        }
    }

    #[test]
    fn dynamic_furnace_declares_humidity_ports_and_non_dynamic_does_not() {
        let dynamic_cfg = dynamic_ducted_furnace_config("Gas Furnace", 10_000.0);
        let env = dynamic_env(18.0);
        let eq = EquipmentRegistry::new()
            .create("Gas Furnace", dynamic_cfg.clone())
            .unwrap();
        // create() does not run init; initialise to rebuild the declared ports.
        let mut eq = eq;
        eq.init(&dynamic_cfg, &env).unwrap();
        assert!(
            eq.ports()
                .iter()
                .any(|p| p.port_type == hares_types::PortType::Humidity),
            "dynamic ducted heating declares humidity ports"
        );

        let static_cfg = ducted_furnace_config("Gas Furnace", 10_000.0, 0.8, None, Some(3));
        let mut static_eq = EquipmentRegistry::new()
            .create("Gas Furnace", static_cfg.clone())
            .unwrap();
        static_eq.init(&static_cfg, &env).unwrap();
        assert!(
            !static_eq
                .ports()
                .iter()
                .any(|p| p.port_type == hares_types::PortType::Humidity),
            "non-dynamic heating declares no humidity ports"
        );
    }
    #[test]
    fn dynamic_furnace_fails_closed_without_context_and_on_invalid_leakage() {
        let cfg = dynamic_ducted_furnace_config("Gas Furnace", 10_000.0);
        let environment = dynamic_env(18.0);
        let mut eq = EquipmentRegistry::new()
            .create("Gas Furnace", cfg.clone())
            .unwrap();
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        let err = eq
            .step(
                &environment,
                Duration::from_secs(60),
                &mut PortSlots::from_declarations(eq.ports()),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("DuctStepContext"),
            "missing context must fail closed, got {err}"
        );

        let bad = {
            let duct = dynamic_ducted_furnace_config("Gas Furnace", 10_000.0);
            let mut typed = duct.typed::<GasFurnaceConfig>().unwrap();
            typed.ducts.duct_supply_leakage_frac = Some(0.99);
            typed.ducts.duct_supply_ua_w_k = Some(1_000.0);
            EquipmentConfig::from_typed("bad gas".to_string(), "Gas Furnace".to_string(), typed)
                .unwrap()
        };
        let mut bad_eq = EquipmentRegistry::new()
            .create("Gas Furnace", bad.clone())
            .unwrap();
        let err = bad_eq
            .init(&bad, &environment)
            .expect_err("f_s >= B_s must fail closed at init");
        assert!(err.to_string().contains("k = B_s - f_s"), "got {err}");
    }

    #[test]
    fn dynamic_net_inverted_electric_furnace_holds_off_without_nominal_draw() {
        let base = dynamic_ducted_furnace_config("Electric Furnace", 1_000.0);
        let mut typed = base.typed::<ElectricFurnaceConfig>().unwrap();
        typed.fan_power_w = Some(0.0);
        typed.ducts.duct_supply_ua_w_k = Some(100.0);
        typed.ducts.duct_return_ua_w_k = Some(10.0);
        let cfg = EquipmentConfig::from_typed(
            "net-inverted electric furnace".to_string(),
            "Electric Furnace".to_string(),
            typed,
        )
        .unwrap();
        let mut environment = dynamic_env(18.0);
        environment.weather.outdoor_temp_c = -10.0;
        environment.zones[1].temperature_c = 0.0;
        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.set_duct_step_context(balanced_duct_context());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 1_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&environment), OperatingMode::Heating);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
        assert_eq!(
            eq.core_output()
                .flows
                .electric_w
                .map(|power| power.net_consumption_w()),
            Some(0.0)
        );
        assert_eq!(eq.run_time_s, 0.0, "a held-off step accumulates no runtime");
        assert_eq!(
            eq.nominal_electric_draw_w(),
            None,
            "a zero-draw held-off step must not retain a nominal electrical response base"
        );
    }

    #[test]
    fn dynamic_net_inverted_gas_furnace_accumulates_no_runtime() {
        let base = dynamic_ducted_furnace_config("Gas Furnace", 1_000.0);
        let mut typed = base.typed::<GasFurnaceConfig>().unwrap();
        typed.fan_power_w = Some(0.0);
        typed.ducts.duct_supply_ua_w_k = Some(100.0);
        typed.ducts.duct_return_ua_w_k = Some(10.0);
        let cfg = EquipmentConfig::from_typed(
            "net-inverted gas furnace".to_string(),
            "Gas Furnace".to_string(),
            typed,
        )
        .unwrap();
        let mut environment = dynamic_env(18.0);
        environment.weather.outdoor_temp_c = -10.0;
        environment.zones[1].temperature_c = 0.0;
        let mut eq = GasFurnace::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.set_duct_step_context(balanced_duct_context());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 1_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&environment), OperatingMode::Heating);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
        assert_eq!(eq.run_time_s, 0.0);
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::Off)
        );
    }

    #[test]
    fn dynamic_net_inverted_furnace_preview_reports_no_delivery() {
        let base = dynamic_ducted_furnace_config("Electric Furnace", 1_000.0);
        let mut typed = base.typed::<ElectricFurnaceConfig>().unwrap();
        typed.fan_power_w = Some(0.0);
        typed.ducts.duct_supply_ua_w_k = Some(100.0);
        typed.ducts.duct_return_ua_w_k = Some(10.0);
        let cfg = EquipmentConfig::from_typed(
            "net-inverted furnace preview".to_string(),
            "Electric Furnace".to_string(),
            typed,
        )
        .unwrap();
        let mut environment = dynamic_env(18.0);
        environment.weather.outdoor_temp_c = -10.0;
        environment.zones[1].temperature_c = 0.0;
        let mut eq = ElectricFurnace::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.set_duct_step_context(balanced_duct_context());
        eq.prepare_control(&environment);

        assert!(
            !eq.preview_hvac_call(&environment),
            "the preview must use the same net-delivery hold-off as the committed step"
        );
        assert_eq!(eq.update_control(&environment), OperatingMode::Heating);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
    }

    #[test]
    fn dynamic_furnace_voltage_response_delivery_matches_commit() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            for supply_ua_w_k in [20.0, 40.0, 60.0, 80.0] {
                for voltage_pu in [0.3, 0.5, 0.7] {
                    let base = dynamic_ducted_furnace_config(class, 1_000.0);
                    let cfg = match class {
                        "Gas Furnace" => {
                            let mut typed = base.typed::<GasFurnaceConfig>().unwrap();
                            typed.fan_power_w = Some(300.0);
                            typed.ducts.duct_supply_ua_w_k = Some(supply_ua_w_k);
                            typed.ducts.duct_return_ua_w_k = Some(10.0);
                            EquipmentConfig::from_typed(
                                "dynamic sag gas furnace".to_string(),
                                class.to_string(),
                                typed,
                            )
                            .unwrap()
                        }
                        "Electric Furnace" => {
                            let mut typed = base.typed::<ElectricFurnaceConfig>().unwrap();
                            typed.fan_power_w = Some(0.0);
                            typed.ducts.duct_supply_ua_w_k = Some(supply_ua_w_k);
                            typed.ducts.duct_return_ua_w_k = Some(10.0);
                            EquipmentConfig::from_typed(
                                "dynamic sag electric furnace".to_string(),
                                class.to_string(),
                                typed,
                            )
                            .unwrap()
                        }
                        other => panic!("no sag fixture for {other}"),
                    };
                    let mut environment = dynamic_env(18.0);
                    environment.weather.outdoor_temp_c = -10.0;
                    environment.zones[1].temperature_c = 0.0;
                    environment.grid.voltage_pu = voltage_pu;
                    let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
                    eq.init(&cfg, &environment).unwrap();
                    eq.set_duct_step_context(balanced_duct_context());
                    eq.prepare_control(&environment);
                    eq.apply_control(&ControlSignal::IdealCapacity {
                        capacity_w: 500.0,
                        degraded: false,
                    })
                    .unwrap();
                    let previewed = eq.preview_hvac_call(&environment);
                    eq.update_control(&environment);
                    let predicted = eq.ideal_capacity_has_delivery(&environment, 20.0, 500.0);
                    let mut ports = PortSlots::from_declarations(eq.ports());
                    eq.step(&environment, Duration::from_secs(60), &mut ports)
                        .unwrap();
                    let served = eq.core_output().flows.thermal_output_w.unwrap();
                    assert_eq!(
                        predicted,
                        served > 1.0,
                        "{class}, UA={supply_ua_w_k}, voltage={voltage_pu}: predicate={predicted}, served={served}"
                    );
                    assert_eq!(
                        previewed,
                        served > 0.0,
                        "{class}, UA={supply_ua_w_k}, voltage={voltage_pu}: preview={previewed}, served={served}"
                    );
                }
            }
        }
    }

    #[test]
    fn dynamic_partial_bus_scales_duct_runtime_with_coil_and_fan() {
        const AVAILABILITY: f64 = 0.25;
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let run = |availability: f64| {
                let mut env = dynamic_env(18.0);
                if availability < 1.0 {
                    env.grid.voltage_pu = 0.0;
                    env.grid.island_bus_voltage_pu = Some(1.0);
                    env.grid.main_energized_fraction = availability;
                }
                let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &env).unwrap();
                eq.set_duct_step_context(balanced_duct_context());
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 4_000.0,
                    degraded: false,
                })
                .unwrap();
                eq.update_control(&env);
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
                let served = ports.thermal[0]
                    .sensible_for_category(hares_types::ThermalCategory::HvacHeating);
                let duct =
                    ports.thermal[1].sensible_for_category(hares_types::ThermalCategory::DuctLoss);
                let infiltration = eq.telemetry().get(tk::DUCT_INFILTRATION_W).unwrap();
                let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
                (env, eq, served, duct, infiltration, plr)
            };
            let full = run(1.0);
            let partial = run(AVAILABILITY);
            assert_eq!(full.5, partial.5, "{class}: availability changed PLR");
            assert!(full.4.abs() > 1.0, "{class}: no duct infiltration");

            let stage = hares_physics::duct_model::DuctStage {
                mass_flow_kg_s: super::super::hvac_core::AIRFLOW_HEATING_M3_S_PER_W
                    * 10_000.0
                    * super::super::duct_distribution::STANDARD_AIR_DENSITY_KG_M3,
                supply_ua_w_k: 20.0,
                return_ua_w_k: 10.0,
                supply_leakage_frac: 0.05,
                return_leakage_frac: 0.03,
                interzone_mixing_kg_s: 0.0,
            }
            .prepare()
            .unwrap();
            let served_zone = &partial.0.zones[0];
            let duct_zone = &partial.0.zones[1];
            let conditions = hares_physics::duct_model::DuctConditions {
                zone_temp_c: served_zone.temperature_c,
                zone_humidity_ratio: served_zone.humidity_ratio,
                duct_zone_temp_c: duct_zone.temperature_c,
                duct_zone_humidity_ratio: duct_zone.humidity_ratio,
                outdoor_temp_c: partial.0.weather.outdoor_temp_c,
                outdoor_humidity_ratio: partial.0.weather.outdoor_humidity_ratio,
                outdoor_air_density_kg_m3: hares_physics::air_properties::moist_air_density_kg_m3(
                    partial.0.weather.pressure_pa(),
                    partial.0.weather.outdoor_temp_c,
                    partial.0.weather.outdoor_humidity_ratio,
                ),
            };
            let context = balanced_duct_context();
            let expected = stage
                .forward(
                    &conditions,
                    Some(&context),
                    &hares_physics::duct_model::DuctOperation {
                        part_load_ratio: partial.5,
                        runtime_fraction: full.5 * AVAILABILITY,
                        airstream_sensible_w: 10_300.0 * partial.5 * AVAILABILITY,
                        airstream_latent_w: 0.0,
                        on_cycle_sensible_w: 10_300.0,
                    },
                )
                .unwrap();
            assert!(
                (partial.2 - expected.served_sensible_w).abs() < 1e-6,
                "{class}: partial served heat {} must match {}",
                partial.2,
                expected.served_sensible_w
            );
            assert!(
                (partial.3 - expected.duct_zone_sensible_w).abs() < 1e-6,
                "{class}: partial duct-zone heat {} must match {}",
                partial.3,
                expected.duct_zone_sensible_w
            );
            assert!(
                (partial.4 - expected.infiltration_sensible_w).abs() < 1e-6,
                "{class}: partial infiltration {} must match {}",
                partial.4,
                expected.infiltration_sensible_w
            );
        }
    }

    #[test]
    fn dynamic_furnace_partial_bus_request_delivery_matches_commit() {
        let base = dynamic_ducted_furnace_config("Electric Furnace", 1_000.0);
        let mut typed = base.typed::<ElectricFurnaceConfig>().unwrap();
        typed.fan_power_w = Some(0.0);
        typed.ducts.duct_supply_ua_w_k = Some(60.0);
        typed.ducts.duct_return_ua_w_k = Some(10.0);
        let cfg = EquipmentConfig::from_typed(
            "dynamic partial-bus electric furnace".to_string(),
            "Electric Furnace".to_string(),
            typed,
        )
        .unwrap();
        let mut environment = dynamic_env(18.0);
        environment.weather.outdoor_temp_c = -10.0;
        environment.zones[1].temperature_c = 0.0;
        environment.grid.voltage_pu = 0.0;
        environment.grid.island_bus_voltage_pu = Some(1.0);
        environment.grid.main_energized_fraction = 0.5;
        for direction in [
            hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
            hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
        ] {
            let mut eq = ElectricFurnace::new(cfg.clone());
            eq.init(&cfg, &environment).unwrap();
            eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
                mechanical_direction: direction,
                ..balanced_duct_context()
            });
            eq.prepare_control(&environment);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 500.0,
                degraded: false,
            })
            .unwrap();
            let availability =
                hares_types::BusAvailability::of(&environment.grid, eq.electrical_bus_id());
            let projected =
                super::super::duct_distribution::simple_heating_dynamic_request_delivery(
                    &eq.hvac,
                    &environment,
                    eq.rated_capacity_w + eq.fan_power_w,
                    eq.served_full_on_sensible_w(&environment),
                    500.0,
                    availability.fraction(),
                )
                .unwrap()
                .unwrap();

            eq.update_control(&environment);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            let served = eq.core_output().flows.thermal_output_w.unwrap();
            assert!(
                (projected - served).abs() < 1e-6,
                "{direction:?}: projected delivery {projected} W must match committed delivery {served} W"
            );
        }
    }

    #[test]
    fn dynamic_furnace_zero_ideal_request_previews_no_delivery() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let environment = dynamic_env(18.0);
            let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            eq.init(&cfg, &environment).unwrap();
            eq.set_duct_step_context(balanced_duct_context());
            eq.prepare_control(&environment);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 0.0,
                degraded: false,
            })
            .unwrap();

            assert!(
                !eq.preview_hvac_call(&environment),
                "{class}: an arrived zero request must not preview a heating call"
            );
            eq.update_control(&environment);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
        }
    }

    #[test]
    fn dynamic_furnace_checkpoint_restore_requires_fresh_context_and_matches_continuous_step() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let environment = dynamic_env(18.0);
            let mut continuous = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            continuous.init(&cfg, &environment).unwrap();
            continuous.set_duct_step_context(balanced_duct_context());
            let mut continuous_ports = PortSlots::from_declarations(continuous.ports());
            for _ in 0..2 {
                continuous
                    .apply_control(&ControlSignal::IdealCapacity {
                        capacity_w: 4_000.0,
                        degraded: false,
                    })
                    .unwrap();
                continuous.update_control(&environment);
                continuous
                    .step(&environment, Duration::from_secs(60), &mut continuous_ports)
                    .unwrap();
                continuous_ports.zero();
            }
            let checkpoint = continuous.save_state().unwrap();

            let mut restored = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            restored.init(&cfg, &environment).unwrap();
            // A stale pre-restore context must be cleared by load_state.
            restored.set_duct_step_context(balanced_duct_context());
            restored.load_state(&checkpoint).unwrap();
            let err = restored
                .step(
                    &environment,
                    Duration::from_secs(60),
                    &mut PortSlots::from_declarations(restored.ports()),
                )
                .expect_err("a restored dynamic furnace must require fresh duct airflow");
            assert!(
                err.to_string().contains("DuctStepContext"),
                "{class}: restore must clear the replaced run's duct context, got {err}"
            );

            restored.set_duct_step_context(balanced_duct_context());
            let mut restored_ports = PortSlots::from_declarations(restored.ports());
            for (eq, ports) in [
                (&mut continuous, &mut continuous_ports),
                (&mut restored, &mut restored_ports),
            ] {
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 4_000.0,
                    degraded: false,
                })
                .unwrap();
                eq.update_control(&environment);
                eq.step(&environment, Duration::from_secs(60), ports)
                    .unwrap();
            }

            for key in [
                tk::THERMAL_OUTPUT_W,
                tk::ELECTRIC_KW,
                tk::FUEL_INPUT_W,
                tk::DUCT_LOSS_W,
                tk::DUCT_INFILTRATION_W,
                tk::PART_LOAD_RATIO,
            ] {
                assert_eq!(
                    continuous.telemetry().get(key).map(f64::to_bits),
                    restored.telemetry().get(key).map(f64::to_bits),
                    "{class}: {key} must resume bitwise on the first post-restore step"
                );
            }
            for (category, zone) in [
                (hares_types::ThermalCategory::HvacHeating, ZoneId(1)),
                (hares_types::ThermalCategory::DuctLoss, ZoneId(2)),
            ] {
                let value = |ports: &PortSlots| {
                    ports
                        .thermal
                        .iter()
                        .find(|accumulator| accumulator.zone == zone)
                        .map(|accumulator| accumulator.sensible_for_category(category).to_bits())
                };
                assert_eq!(
                    value(&continuous_ports),
                    value(&restored_ports),
                    "{class}: {category:?} zone {zone:?} must match continuous"
                );
            }
        }
    }

    #[test]
    fn dynamic_furnace_ideal_request_does_not_override_forced_off() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            for (label, signal) in [
                (
                    "mode override",
                    ControlSignal::ModeOverride {
                        mode: OperatingMode::Off,
                    },
                ),
                (
                    "grid emergency",
                    ControlSignal::DemandResponse {
                        level: DRLevel::GridEmergency,
                        duration_s: Some(60.0),
                    },
                ),
            ] {
                let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
                let environment = dynamic_env(18.0);
                let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &environment).unwrap();
                eq.set_duct_step_context(balanced_duct_context());
                eq.prepare_control(&environment);
                eq.apply_control(&signal).unwrap();
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 4_000.0,
                    degraded: false,
                })
                .unwrap();

                assert_eq!(eq.update_control(&environment), OperatingMode::Off);
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&environment, Duration::from_secs(60), &mut ports)
                    .unwrap();
                assert_eq!(
                    eq.core_output().flows.thermal_output_w,
                    Some(0.0),
                    "{class}: {label} must keep the furnace off despite a later ideal request"
                );
                assert_eq!(
                    eq.core_output()
                        .flows
                        .electric_w
                        .map(|power| power.net_consumption_w()),
                    Some(0.0),
                    "{class}: {label} must not consume blower or element power"
                );
                assert_eq!(
                    eq.core_output()
                        .flows
                        .fuel_w
                        .map_or(0.0, |power| power.consumption_w),
                    0.0,
                    "{class}: {label} must not consume fuel"
                );
            }
        }
    }

    #[test]
    fn furnace_checkpoint_restore_preserves_mode_duration_and_min_on_blocking() {
        use super::ThermostatMode;

        fn with_min_cycle_times(mut cfg: EquipmentConfig) -> EquipmentConfig {
            cfg.test_extras_mut()
                .insert("min_on_time_s".into(), 120.0.into());
            cfg.test_extras_mut()
                .insert("min_off_time_s".into(), 180.0.into());
            cfg
        }
        fn step_once(eq: &mut dyn Equipment, env: &EnvironmentState) {
            eq.update_control(env);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(env, Duration::from_secs(60), &mut ports)
                .expect("furnace steps");
        }

        macro_rules! check_furnace {
            ($ty:ty, $class:literal, $base_cfg:expr) => {{
                let cfg = with_min_cycle_times($base_cfg);
                let neutral = env(21.0);
                let t0 = neutral.current_time;
                let mut continuous = <$ty>::new(cfg.clone());
                continuous.init(&cfg, &neutral).expect("furnace inits");
                step_once(&mut continuous, &neutral);
                assert_eq!(
                    continuous.hvac.thermostat_fsm.mode,
                    ThermostatMode::Deadband,
                    "{}: precondition: neutral zone holds Deadband",
                    $class
                );

                let mut cold = env(15.0);
                cold.current_time = t0 + ChronoDuration::seconds(60);
                step_once(&mut continuous, &cold);
                assert_eq!(
                    continuous.hvac.thermostat_fsm.mode,
                    ThermostatMode::Heating,
                    "{}: precondition: the cold zone starts a heating run",
                    $class
                );
                let checkpoint = continuous.save_state().expect("checkpoint");

                let mut restored = <$ty>::new(cfg.clone());
                restored
                    .init(&cfg, &neutral)
                    .expect("restored furnace inits");
                restored
                    .load_state(&checkpoint)
                    .expect("checkpoint restores");

                let mut blocked = env(25.0);
                blocked.current_time = t0 + ChronoDuration::seconds(120);
                step_once(&mut continuous, &blocked);
                step_once(&mut restored, &blocked);
                for (label, eq) in [("continuous", &continuous), ("restored", &restored)] {
                    assert_eq!(
                        eq.hvac.thermostat_fsm.mode,
                        ThermostatMode::Heating,
                        "{}: {label} must hold Heating inside min_on_time_s",
                        $class
                    );
                    assert_eq!(
                        eq.telemetry().get(tk::MODE_DURATION_S),
                        Some(60.0),
                        "{}: {label} MODE_DURATION_S must count from the original mode start",
                        $class
                    );
                }

                let mut released = env(25.0);
                released.current_time = t0 + ChronoDuration::seconds(180);
                step_once(&mut continuous, &released);
                step_once(&mut restored, &released);
                assert_eq!(
                    continuous.hvac.thermostat_fsm.mode, restored.hvac.thermostat_fsm.mode,
                    "{}: restored and continuous modes agree once min_on_time_s elapses",
                    $class
                );
                assert_eq!(
                    continuous.telemetry().get(tk::MODE_DURATION_S),
                    restored.telemetry().get(tk::MODE_DURATION_S),
                    "{}: restored and continuous MODE_DURATION_S agree after release",
                    $class
                );
                assert_eq!(
                    restored.hvac.thermostat_fsm.mode,
                    ThermostatMode::Deadband,
                    "{}: release turns the warm zone's heating off",
                    $class
                );
            }};
        }

        check_furnace!(
            ElectricFurnace,
            "Electric Furnace",
            ef_config(10_000.0, 1.0)
        );
        check_furnace!(GasFurnace, "Gas Furnace", gf_config(10_000.0, 0.8));
    }

    /// A standalone dynamic furnace at 60 s previews and commits full duty
    /// exactly like a saturated solver request across both the live dynamic
    /// path and the static-fallback path.
    #[test]
    fn furnace_standalone_dynamic_full_duty_preview_matches_saturated_request_bitwise() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let environment = dynamic_env(18.0);
            for (label, direction) in [
                (
                    "dynamic",
                    hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
                ),
                (
                    "static fallback",
                    hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
                ),
            ] {
                let context = hares_physics::duct_model::DuctStepContext {
                    mechanical_direction: direction,
                    ..balanced_duct_context()
                };

                let mut standalone = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
                standalone.init(&cfg, &environment).unwrap();
                standalone.set_duct_step_context(context);
                standalone.prepare_control(&environment);
                assert!(
                    standalone.preview_hvac_call(&environment),
                    "{class} {label}: standalone full-duty call must preview"
                );
                assert_eq!(
                    standalone.update_control(&environment),
                    OperatingMode::Heating,
                    "{class} {label}"
                );
                let mut standalone_ports = PortSlots::from_declarations(standalone.ports());
                standalone
                    .step(&environment, Duration::from_secs(60), &mut standalone_ports)
                    .unwrap();

                let mut saturated = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
                saturated.init(&cfg, &environment).unwrap();
                saturated.set_duct_step_context(context);
                saturated.prepare_control(&environment);
                saturated
                    .apply_control(&ControlSignal::IdealCapacity {
                        capacity_w: 1_000_000.0,
                        degraded: false,
                    })
                    .unwrap();
                assert!(
                    saturated.preview_hvac_call(&environment),
                    "{class} {label}: saturated solver request must preview"
                );
                assert_eq!(
                    saturated.update_control(&environment),
                    OperatingMode::Heating,
                    "{class} {label}"
                );
                let mut saturated_ports = PortSlots::from_declarations(saturated.ports());
                saturated
                    .step(&environment, Duration::from_secs(60), &mut saturated_ports)
                    .unwrap();

                for key in [
                    tk::THERMAL_OUTPUT_W,
                    tk::ELECTRIC_KW,
                    tk::FUEL_INPUT_W,
                    tk::DUCT_LOSS_W,
                    tk::DUCT_INFILTRATION_W,
                    tk::PART_LOAD_RATIO,
                ] {
                    assert_eq!(
                        standalone.telemetry().get(key).map(f64::to_bits),
                        saturated.telemetry().get(key).map(f64::to_bits),
                        "{class} {label}: {key} must match bitwise"
                    );
                }
                for (category, zone) in [
                    (hares_types::ThermalCategory::HvacHeating, ZoneId(1)),
                    (hares_types::ThermalCategory::DuctLoss, ZoneId(2)),
                ] {
                    let value = |ports: &PortSlots| {
                        ports
                            .thermal
                            .iter()
                            .find(|accumulator| accumulator.zone == zone)
                            .map(|accumulator| {
                                accumulator.sensible_for_category(category).to_bits()
                            })
                    };
                    assert_eq!(
                        value(&standalone_ports),
                        value(&saturated_ports),
                        "{class} {label}: {category:?} zone {zone:?} must match bitwise"
                    );
                }
            }
        }
    }

    /// The single-resolution step matches the previous two-resolution
    /// evaluation bit for bit on both the dynamic and static-fallback paths.
    #[test]
    fn furnace_single_resolution_step_matches_two_resolution_reference_bitwise() {
        macro_rules! check_class {
            ($class:literal, $new:expr, $cfg:expr, $direction:expr, $label:expr) => {{
                let cfg = $cfg;
                let environment = dynamic_env(18.0);
                let mut eq = $new(cfg.clone());
                eq.init(&cfg, &environment).unwrap();
                eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
                    mechanical_direction: $direction,
                    ..balanced_duct_context()
                });
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 4_000.0,
                    degraded: false,
                })
                .unwrap();
                eq.update_control(&environment);
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&environment, Duration::from_secs(60), &mut ports)
                    .unwrap();

                let full_on_sensible_w = eq.rated_capacity_w + eq.fan_power_w;
                let inverse_resolution = eq.hvac.resolve_dynamic_duct(&environment).unwrap();
                let reference_step =
                    super::super::duct_distribution::resolve_simple_heating_dynamic(
                        &inverse_resolution,
                        full_on_sensible_w,
                        4_000.0,
                    )
                    .unwrap();
                let delivery_resolution = eq.hvac.resolve_dynamic_duct(&environment).unwrap();
                let availability =
                    hares_types::BusAvailability::of(&environment.grid, eq.electrical_bus_id())
                        .fraction();
                let (reference_duty, reference_thermal_w, reference_duct_loss_w) =
                    match reference_step {
                        super::super::duct_distribution::SimpleDynamicStep::Dynamic {
                            plr,
                            delivery,
                        } => {
                            let duty = if delivery.held_off { 0.0 } else { plr };
                            let total_sensible_w =
                                eq.rated_capacity_w * duty + eq.fan_power_w * duty;
                            let delivery =
                                super::super::duct_distribution::evaluate_dynamic_step_delivery(
                                    &delivery_resolution,
                                    duty,
                                    availability,
                                    total_sensible_w,
                                    0.0,
                                )
                                .unwrap()
                                .unwrap();
                            (
                                duty,
                                delivery.served_sensible_w + delivery.served_latent_w,
                                delivery.duct_loss_w,
                            )
                        }
                        super::super::duct_distribution::SimpleDynamicStep::StaticFallback {
                            served_fraction,
                        } => {
                            let duty = if served_fraction > 0.0 && full_on_sensible_w > 0.0 {
                                (4_000.0 / served_fraction / full_on_sensible_w).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let total_sensible_w =
                                eq.rated_capacity_w * duty + eq.fan_power_w * duty;
                            (
                                duty,
                                total_sensible_w * served_fraction,
                                total_sensible_w * (1.0 - served_fraction),
                            )
                        }
                    };

                assert_eq!(
                    eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap().to_bits(),
                    reference_duty.to_bits(),
                    "{} {}: PLR must match the two-resolution reference",
                    $class,
                    $label
                );
                assert_eq!(
                    eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap().to_bits(),
                    reference_thermal_w.to_bits(),
                    "{} {}: thermal output must match the two-resolution reference",
                    $class,
                    $label
                );
                assert_eq!(
                    eq.telemetry().get(tk::DUCT_LOSS_W).unwrap().to_bits(),
                    reference_duct_loss_w.to_bits(),
                    "{} {}: duct loss must match the two-resolution reference",
                    $class,
                    $label
                );
            }};
        }

        for direction in [
            hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
            hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
        ] {
            let label = if matches!(
                direction,
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced
            ) {
                "dynamic"
            } else {
                "static fallback"
            };
            let gas_cfg = dynamic_ducted_furnace_config("Gas Furnace", 10_000.0);
            check_class!("Gas Furnace", GasFurnace::new, gas_cfg, direction, label);
            let electric_cfg = dynamic_ducted_furnace_config("Electric Furnace", 10_000.0);
            check_class!(
                "Electric Furnace",
                ElectricFurnace::new,
                electric_cfg,
                direction,
                label
            );
        }
    }

    /// A zero dynamic request still resolves the duct context fail-closed
    /// before short-circuiting the duty to zero, and the static fallback
    /// short-circuits the same way.
    #[test]
    fn dynamic_furnace_zero_request_resolves_fail_closed_then_short_circuits() {
        for class in ["Gas Furnace", "Electric Furnace"] {
            let cfg = dynamic_ducted_furnace_config(class, 10_000.0);
            let environment = dynamic_env(18.0);
            let mut missing = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            missing.init(&cfg, &environment).unwrap();
            missing
                .apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 0.0,
                    degraded: false,
                })
                .unwrap();
            let err = missing
                .step(
                    &environment,
                    Duration::from_secs(60),
                    &mut PortSlots::from_declarations(missing.ports()),
                )
                .expect_err("a zero request without duct context must fail closed");
            assert!(
                err.to_string().contains("DuctStepContext"),
                "{class}: expected missing-context failure, got {err}"
            );

            let mut fallback = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            fallback.init(&cfg, &environment).unwrap();
            fallback.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
                mechanical_direction:
                    hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
                ..balanced_duct_context()
            });
            fallback
                .apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 0.0,
                    degraded: false,
                })
                .unwrap();
            fallback.update_control(&environment);
            let mut ports = PortSlots::from_declarations(fallback.ports());
            fallback
                .step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(
                fallback.telemetry().get(tk::PART_LOAD_RATIO),
                Some(0.0),
                "{class}: zero request must short-circuit to zero duty"
            );
            assert_eq!(
                fallback.telemetry().get(tk::THERMAL_OUTPUT_W),
                Some(0.0),
                "{class}: zero request must deliver nothing"
            );
        }
    }

    #[test]
    fn hvac_continuity_resets_furnace_local_state_and_keeps_configured_bounds() {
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
                    .unwrap_or_else(|| panic!("{}: furnace captures continuity", $label));

                let mut replacement = ($new)(cfg.clone());
                replacement.init(&cfg, &environment).unwrap();
                replacement.hvac.thermostat_fsm.min_on_time_s = 120.0;
                replacement.hvac.thermostat_fsm.min_off_time_s = 180.0;
                replacement.hvac.thermostat_fsm.mode = ThermostatMode::Heating;
                replacement.hvac.runtime.duty_cycle = 0.8;
                replacement.hvac.runtime.ideal_capacity_request_w = Some(2_500.0);
                replacement.hvac.control.max_capacity_fraction = 0.3;
                replacement.operating_mode = OperatingMode::Heating;
                replacement.run_time_s = 600.0;
                replacement.use_ideal = true;
                replacement.mode_override = Some(OperatingMode::Off);
                replacement.dr_level = DRLevel::Critical;
                replacement.dr_duration_remaining_s = Some(120.0);
                replacement.telemetry.set(tk::ELECTRIC_KW, 2.5);
                replacement
                    .telemetry
                    .set(tk::OPERATING_MODE, OperatingMode::Heating.as_code());
                replacement.telemetry.set(tk::PART_LOAD_FACTOR, 0.4);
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
                    replacement.telemetry.get(tk::PART_LOAD_FACTOR),
                    Some(1.0),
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
            "Electric Furnace",
            ef_config(10_000.0, 1.0),
            ElectricFurnace::new,
            |replacement: &mut ElectricFurnace| {
                replacement.last_nominal_draw_w = Some(4_321.0);
            },
            |replacement: &ElectricFurnace| {
                assert_eq!(
                    replacement.last_nominal_draw_w, None,
                    "Electric Furnace: stale nominal draw resets"
                );
            }
        );
        check!(
            "Gas Furnace",
            gf_config(10_000.0, 0.8),
            GasFurnace::new,
            |_replacement: &mut GasFurnace| {},
            |_replacement: &GasFurnace| {}
        );
    }
}
