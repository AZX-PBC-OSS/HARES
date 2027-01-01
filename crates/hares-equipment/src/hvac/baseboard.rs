//! Electric baseboard heater model.

use std::borrow::Cow;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentHealthCounts, EquipmentId, ExecutionStage, FuelType, HaresError,
    HvacControllerSnapshot, HvacControllerUpdate, OperatingMode, PortContribution, PortDeclaration,
    PortSlots, ResolvedHvacController, Telemetry, TelemetryField, TelemetrySlotCache,
    ThermalCategory, Warning,
};
use serde::{Deserialize, Serialize};

use hares_types::telemetry_keys as tk;

use crate::hvac::heating_config::ElectricBaseboardConfig;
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
        outage_forces_off, prepare_heating_control, prepare_simple_hvac_controller_update,
        preview_simple_heating_call, register_ebm_telemetry_keys,
        resolve_setpoints_for_control_shortcut, served_zone_ports, simple_heating_forced_off,
        simple_heating_ideal_capacity_has_delivery, simple_heating_ideal_forced_off,
        simple_heating_setpoint_state, simple_hvac_controller_snapshot, step_equivalent_battery,
        unavailable_period_forces_off, update_heating_control,
        validate_checkpointed_simple_heating_controller, write_ebm_telemetry,
    },
};
use crate::config::{constructor_equipment_id, constructor_zone_id};

pub struct ElectricBaseboard {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    hvac: HvacEquipment,
    rated_capacity_w: f64,
    eir: f64,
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
    /// The class ZIP row: resistive element pf 1.0 → Q exactly zero; the
    /// element's draw evaluates the row's real polynomial at the bus
    /// voltage through the recorded deep-sag form (the impedance share,
    /// P = V²/R), and the delivered heat follows the draw.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    telemetry_caches: BaseboardTelemetryCaches,
}

/// Version 2: the thermostat hysteresis is persisted.
/// Version 3: the declared load fraction no longer scales the served surfaces
/// (the sequential allocator sets the served share), so a v2 blob's magnitudes
/// are not the values this build writes and are refused.
/// Version 4: the controller snapshot and finite demand-response duration
/// persist alongside the runtime event band.
const BASEBOARD_CHECKPOINT_VERSION: u32 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BaseboardState {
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
    thermal_output_w: f64,
    mode_override: Option<OperatingMode>,
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
}

/// Slot caches for [`ElectricBaseboard`]'s hot-loop telemetry writes and the
/// shared HVAC helper channels, so a steady-state step resolves each dense
/// slot without hashing its key. A schema change (re-init or restore)
/// refreshes a cache in place.
#[derive(Debug, Default)]
struct BaseboardTelemetryCaches {
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    thermal_output_w: TelemetrySlotCache,
    runtime_fraction: TelemetrySlotCache,
    part_load_ratio: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
    heating_setpoint_c: TelemetrySlotCache,
    helpers: HvacHelperTelemetryCaches,
}

impl ElectricBaseboard {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed("Electric Baseboard"),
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
            telemetry_fields: telemetry_fields(),
            zone_type: None,
        };

        Self {
            descriptor,
            ports: served_zone_ports(&[PortDeclaration::electrical()], zone, false),
            telemetry: default_telemetry(),
            core_output: CoreOutput::default(),
            hvac: HvacEquipment::new(HvacEquipmentType::Baseboard, zone),
            rated_capacity_w: 0.0,
            eir: 1.0,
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
            telemetry_caches: BaseboardTelemetryCaches::default(),
        }
    }
}

impl Equipment for ElectricBaseboard {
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
        BASEBOARD_CHECKPOINT_VERSION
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
        let typed = require_typed_with_source_context::<ElectricBaseboardConfig>(
            config,
            "Electric Baseboard",
        )?;
        typed.validate()?;
        self.hvac.init(config, env)?;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.hvac.config.duct_dse = 1.0;
        self.hvac.config.duct_zone_id = None;
        self.hvac.config.basement_heat_frac = 0.0;
        self.hvac.config.basement_zone_id = None;
        self.hvac.update_zone_heat_fractions()?;
        self.hvac.rebuild_thermal_ports(&mut self.ports, false);
        self.descriptor.zone = self.hvac.config.zone_id;
        self.rated_capacity_w = typed.capacity_w.max(0.0);
        self.eir = typed.eir;
        self.hvac.config.eir_by_stage = vec![self.eir];
        self.hvac.config.heating_capacities_w = vec![self.rated_capacity_w];
        self.operating_mode = OperatingMode::Off;
        self.run_time_s = 0.0;
        self.telemetry = default_telemetry();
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
            "Electric Baseboard",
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
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the resistive element's draw and its delivered
        // heat evaluate the row's real polynomial at the ACTUAL bus
        // voltage (the impedance share, P = V²/R, the row's declared
        // shares honored). The control composition (duty) acts on the
        // rated draw; the voltage response multiplies the result. The
        // declared load fraction no longer scales the served surface; the
        // sequential allocator sets the control request and a zero fraction
        // is held in `Standby` by the control pass.
        let voltage_multiplier = self
            .zip
            .deep_sag_real_multiplier(env.grid.bus_voltage_pu(self.electrical_bus_id()));
        let thermal_output_w = self.rated_capacity_w * duty * voltage_multiplier;
        let electric_w = thermal_output_w * self.eir;
        let reactive_power_var = self.zip.reactive_var_cached(
            &self.zip_pf_cache,
            electric_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the element draws and delivers heat for
        // the energized fraction.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(electric_w);
        let electric_w = availability.served(electric_w);
        let reactive_power_var = availability.served(reactive_power_var);
        let thermal_output_w = availability.served(thermal_output_w);
        let ebm_window = step_equivalent_battery(&self.hvac, env)?;

        if thermal_output_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (electric_w),
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
            self.hvac.write_zone_thermal_contributions(
                ports,
                thermal_output_w,
                0.0,
                ThermalCategory::HvacHeating,
            )?;
            self.run_time_s += dt.as_secs_f64();
        }

        let has_nonzero_flow = electric_w > 0.0 || thermal_output_w != 0.0;
        self.operating_mode = self
            .operating_mode
            .resolve_idle(has_nonzero_flow, Some(thermal_output_w));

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
        // The runtime fraction and the part-load ratio coincide for a
        // resistance element: it delivers `duty` of rated for the whole step
        // and draws for that same fraction (EnergyPlus HeatingCoils.cc:1873:
        // `ElecUseLoad *= PartLoadRatio`).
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
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.operating_mode.as_code(),
        );
        let sp = self.hvac.effective_setpoints();
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heating_setpoint_c,
            tk::HEATING_SETPOINT_C,
            sp.heating_c,
        );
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
                fuel_w: None,
                thermal_output_w: Some(thermal_output_w),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.operating_mode),
                soc: None,
                speed_index: None,
                setpoint_c: Some(sp.heating_c),
            },
            performance: CorePerformance::default(),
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
            &BaseboardState {
                mode: self.hvac.thermostat_fsm.mode,
                duty_cycle: self.hvac.runtime.duty_cycle,
                last_mode_switch_at: self.hvac.thermostat_fsm.last_mode_switch_at,
                runtime_setpoints: self.hvac.thermostat_fsm.runtime_setpoints,
                thermostat_hysteresis_c: self.hvac.thermostat_fsm.thermostat.hysteresis_c,
                controller: simple_hvac_controller_snapshot(&self.hvac),
                operating_mode: self.operating_mode,
                run_time_s: self.run_time_s,
                electric_w: self.telemetry.get(tk::ELECTRIC_KW).unwrap_or(0.0),
                thermal_output_w: self.telemetry.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                mode_override: self.mode_override,
                dr_level: self.dr_level,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
            },
            Self::checkpoint_version(),
            "Baseboard",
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
        crate::serial::rollback_core_snapshot(state, "Baseboard", self.descriptor().id, |snap| {
            let force_ideal_capacity = snap.extra_bool("Baseboard", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.hvac.force_ideal_capacity = force_ideal_capacity;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: BaseboardState = load_versioned(
            state,
            Self::checkpoint_version(),
            "Baseboard",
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
            "Electric Baseboard",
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
            .insert(tk::THERMAL_OUTPUT_W, decoded.thermal_output_w);
        self.telemetry
            .insert(tk::OPERATING_MODE, decoded.operating_mode.as_code());
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal: the flows from the
        // checkpointed `electric_w`/`thermal_output_w`, the mode from
        // the checkpointed `operating_mode` (the pair the step published
        // was guard-valid), the setpoint from the restored thermostat
        // state. The reactive ZIP power is not checkpointed and
        // publishes as 0. `CoreOutput::default()` (all fields `None`)
        // violates the presence rules for every declared capability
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
            "Electric Baseboard",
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

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Electric Baseboard",
        Box::new(|config| Box::new(ElectricBaseboard::new(config))),
    );
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(6);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::THERMAL_OUTPUT_W, 0.0);
    telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
    telemetry.insert(tk::PART_LOAD_RATIO, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::COOLING_SETPOINT_C, 0.0);
    telemetry
}

fn telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(tk::ELECTRIC_KW, "Electric baseboard active power draw"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::power_w(
            tk::THERMAL_OUTPUT_W,
            "Delivered sensible zone heat (baseboard bypasses ducts)",
        ),
        TelemetryField::ratio(
            tk::RUNTIME_FRACTION,
            "Fraction of the step the element runs (equals the part-load ratio)",
        )
        .not_nullable(),
        TelemetryField::ratio(
            tk::PART_LOAD_RATIO,
            "Delivered capacity as a fraction of rated",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 1=Heating",
        ),
        TelemetryField::temp_c(
            tk::HEATING_SETPOINT_C,
            "Active heating setpoint from thermostat schedule",
        ),
        TelemetryField::temp_c(
            tk::COOLING_SETPOINT_C,
            "Active cooling setpoint from thermostat schedule",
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
    use hares_types::{BoundaryPolicy, ScheduleSource};
    use hares_types::{
        ControlSignal, CoreCapabilities, DRLevel, EnvironmentState, ExecutionStage, GridState,
        HaresError, HvacControllerSnapshot, HvacControllerUpdate, OperatingMode, PortSlots,
        ThermalAccumulator, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::{BASEBOARD_CHECKPOINT_VERSION, BaseboardState, ElectricBaseboard, ThermostatMode};

    use crate::hvac::heating_config::ElectricBaseboardConfig;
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

    fn config(capacity_w: f64) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: Some(1),
                capacity_w,
                ..ElectricBaseboardConfig::default()
            },
        )
        .unwrap()
    }

    fn config_without_zone() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: None,
                capacity_w: 3_000.0,
                ..ElectricBaseboardConfig::default()
            },
        )
        .unwrap()
    }

    /// HVAC conditions the dwelling's conditioned zone: with no zone_id the
    /// unit resolves the zone map's indoor role, wherever that zone sits in
    /// the zone list.
    #[test]
    fn baseboard_without_zone_id_serves_the_zone_map_indoor_zone() {
        let mut cfg = config_without_zone();
        let mut zone_map = hares_types::ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(3),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        cfg.zone_map = Some(zone_map);
        let mut e = env(18.0);
        e.zones[0].id = ZoneId(3);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        assert_eq!(eq.descriptor().zone, Some(ZoneId(3)));
        assert!(
            eq.ports()
                .iter()
                .filter(|p| p.port_type == hares_types::PortType::Thermal)
                .all(|p| p.zone == Some(ZoneId(3))),
            "the thermal port must target the resolved indoor zone"
        );
    }

    /// With neither a zone_id nor a zone map there is no zone to condition.
    #[test]
    fn baseboard_init_errors_without_a_zone() {
        let cfg = config_without_zone();
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0))
            .expect_err("no zone_id and no zone map must fail init");
        assert!(
            err.to_string().contains("Baseboard"),
            "the error must name the unit, got: {err}"
        );
    }

    /// A malformed `setpoint.heating_setpoint_source` fails init through the
    /// contextual source parser, naming the equipment, key, received value,
    /// and serde error, rather than the generic whole-config deserialization
    /// error the typed boundary would raise first.
    #[test]
    fn baseboard_init_rejects_a_malformed_setpoint_source_with_its_config_context() {
        let mut cfg = config(3_000.0);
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
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0))
            .expect_err("a malformed setpoint source must fail init");
        let message = err.to_string();
        assert!(
            message.contains("Baseboard: heating_setpoint_source"),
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
    fn baseboard_forces_dse_to_one_and_writes_direct_zone_heat() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        assert!((eq.hvac.config.duct_dse - 1.0).abs() < 1e-12);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!((ports.electrical.net_active_w() - 3000.0).abs() < 1.0);
        assert!((ports.thermal[0].sensible_gain_w - 3_000.0).abs() < 1e-9);
    }

    /// Grid outage (de-energized bus): the resistance elements have no
    /// supply — forced off at the control level (zero draw, zero delivered
    /// heat). Islanded homes keep heating; control resumes on restoration.
    #[test]
    fn grid_outage_forces_baseboard_off_and_islanded_home_keeps_heating() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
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

        // Islanded: bus energized by a backup source → heating proceeds.
        let mut env_islanded = env(18.0);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        env_islanded.current_time += ChronoDuration::minutes(1);
        assert_eq!(eq.update_control(&env_islanded), OperatingMode::Heating);
        ports.zero();
        eq.step(&env_islanded, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!((ports.electrical.net_active_w() - 3_000.0).abs() < 1.0);
        assert!((ports.thermal[0].sensible_gain_w - 3_000.0).abs() < 1e-9);

        // Restoration: heating resumes.
        let mut env_restored = env(18.0);
        env_restored.current_time += ChronoDuration::minutes(2);
        assert_eq!(eq.update_control(&env_restored), OperatingMode::Heating);
    }

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` (presence rules and the
    /// mode/flow guard). Pre-fix, the restore published
    /// `CoreOutput::default()` — all fields `None` against the declared
    /// ELECTRIC/REACTIVE/HAS_MODE/THERMAL/HAS_SETPOINT capabilities.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = ElectricBaseboard::new(cfg);
        restored.init(&config(3_000.0), &env).unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a baseboard checkpoint must restore a contract-valid output");
    }

    #[test]
    fn checkpoint_restore_preserves_min_on_hold() {
        let mut typed = ElectricBaseboardConfig {
            zone_id: Some(1),
            capacity_w: 3_000.0,
            ..ElectricBaseboardConfig::default()
        };
        typed.setpoint.min_on_time_s = Some(180.0);
        let cfg = EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            typed,
        )
        .unwrap();
        let initial = env(18.0);
        let mut continuous = ElectricBaseboard::new(cfg.clone());
        continuous.init(&cfg, &initial).unwrap();
        assert_eq!(continuous.update_control(&initial), OperatingMode::Heating);
        let checkpoint = continuous.save_state().unwrap();

        let mut held = env(30.0);
        held.current_time += ChronoDuration::seconds(60);
        assert_eq!(continuous.update_control(&held), OperatingMode::Heating);
        let mut restored = ElectricBaseboard::new(cfg.clone());
        restored.init(&cfg, &held).unwrap();
        restored.load_state(&checkpoint).unwrap();
        assert_eq!(
            restored.update_control(&held),
            OperatingMode::Heating,
            "restore must preserve the initial on-mode timestamp"
        );

        let mut released = held;
        released.current_time += ChronoDuration::seconds(120);
        assert_eq!(continuous.update_control(&released), OperatingMode::Off);
        assert_eq!(restored.update_control(&released), OperatingMode::Off);
    }

    /// A checkpoint taken mid-cycle restores the live `mode_start_at` and
    /// resumes the same mode-timing and delivered-energy trajectory as an
    /// uninterrupted run, holding the minimum on-time through the restored
    /// step and releasing both runs on the same future transition.
    #[test]
    fn checkpoint_restore_preserves_mode_start_and_matches_continuous_trajectory() {
        let mut typed = ElectricBaseboardConfig {
            zone_id: Some(1),
            capacity_w: 3_000.0,
            ..ElectricBaseboardConfig::default()
        };
        typed.setpoint.min_on_time_s = Some(180.0);
        typed.setpoint.min_off_time_s = Some(120.0);
        let cfg = EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            typed,
        )
        .unwrap();
        let initial = env(18.0);
        let t0 = initial.current_time;
        let step_secs = 60;

        let mut continuous = ElectricBaseboard::new(cfg.clone());
        continuous.init(&cfg, &initial).unwrap();
        assert_eq!(continuous.update_control(&initial), OperatingMode::Heating);
        let mut ports = PortSlots::from_declarations(continuous.ports());
        continuous
            .step(&initial, Duration::from_secs(step_secs), &mut ports)
            .unwrap();
        assert_eq!(
            continuous.hvac.thermostat_fsm.mode_start_at,
            Some(t0),
            "precondition: the heating run starts at the initial instant"
        );
        let checkpoint = continuous.save_state().unwrap();

        let mut restore_seed = env(18.0);
        restore_seed.current_time = t0 + ChronoDuration::seconds(60);
        let mut restored = ElectricBaseboard::new(cfg.clone());
        restored.init(&cfg, &restore_seed).unwrap();
        assert_eq!(
            restored.hvac.thermostat_fsm.mode_start_at,
            Some(restore_seed.current_time),
            "precondition: init starts its own mode clock at the restore instant"
        );
        restored.load_state(&checkpoint).unwrap();
        assert_eq!(
            restored.hvac.thermostat_fsm.mode_start_at,
            continuous.hvac.thermostat_fsm.mode_start_at,
            "restore must preserve the live mode_start_at value"
        );
        assert_eq!(
            restored.hvac.thermostat_fsm.last_mode_switch_at,
            continuous.hvac.thermostat_fsm.last_mode_switch_at
        );
        assert_eq!(
            restored.hvac.thermostat_fsm.mode,
            continuous.hvac.thermostat_fsm.mode
        );

        let mut cumulative_continuous_j = 0.0;
        let mut cumulative_restored_j = 0.0;
        let trajectory = [
            (
                60,
                30.0,
                OperatingMode::Heating,
                ThermostatMode::Heating,
                0,
                true,
            ),
            (
                120,
                30.0,
                OperatingMode::Heating,
                ThermostatMode::Heating,
                0,
                true,
            ),
            (
                180,
                30.0,
                OperatingMode::Off,
                ThermostatMode::Deadband,
                180,
                false,
            ),
            (
                240,
                15.0,
                OperatingMode::Off,
                ThermostatMode::Deadband,
                180,
                false,
            ),
            (
                360,
                15.0,
                OperatingMode::Heating,
                ThermostatMode::Heating,
                360,
                true,
            ),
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
                "offset {offset_s}s: restored and continuous operating modes agree"
            );
            assert_eq!(
                continuous_operating, expected_operating,
                "offset {offset_s}s: continuous operating mode"
            );
            for (label, eq) in [("continuous", &continuous), ("restored", &restored)] {
                assert_eq!(
                    eq.hvac.thermostat_fsm.mode, expected_mode,
                    "{label} offset {offset_s}s: thermostat mode"
                );
                assert_eq!(
                    eq.hvac.thermostat_fsm.mode_start_at,
                    Some(t0 + ChronoDuration::seconds(expected_start_s)),
                    "{label} offset {offset_s}s: mode_start_at"
                );
            }
            assert_eq!(
                restored.hvac.thermostat_fsm.mode_start_at,
                continuous.hvac.thermostat_fsm.mode_start_at,
                "offset {offset_s}s: restored and continuous mode_start_at agree"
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
                "offset {offset_s}s: restored and continuous delivered heat agree on bits"
            );
            assert_eq!(
                restored.telemetry().get(tk::ELECTRIC_KW).map(f64::to_bits),
                continuous
                    .telemetry()
                    .get(tk::ELECTRIC_KW)
                    .map(f64::to_bits),
                "offset {offset_s}s: restored and continuous electric draw agree on bits"
            );
            assert_eq!(
                continuous_delivery > 0.0,
                expected_delivery,
                "offset {offset_s}s: expected delivery state"
            );
            cumulative_continuous_j += continuous_delivery * step_secs as f64;
            cumulative_restored_j += restored_delivery * step_secs as f64;
        }
        assert_eq!(
            cumulative_restored_j.to_bits(),
            cumulative_continuous_j.to_bits(),
            "the restored run delivers the same cumulative energy as the continuous run"
        );
        assert!(cumulative_continuous_j > 0.0);
    }

    #[test]
    fn state_round_trip_preserves_mode() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = ElectricBaseboard::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&state).unwrap();
        assert_eq!(
            restored
                .telemetry()
                .get(hares_types::telemetry_keys::ELECTRIC_KW),
            Some(3000.0)
        );
    }

    #[test]
    fn raw_config_rejected_with_typed_diagnostic() {
        let cfg = EquipmentConfig::raw(
            "BB".to_string(),
            "Electric Baseboard".to_string(),
            std::collections::HashMap::new(),
        );
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let result = eq.init(&cfg, &env(18.0));
        let err = result.expect_err("raw electric baseboard config must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("Electric Baseboard requires typed config"));
        assert!(msg.contains("from_typed"));
    }

    #[test]
    fn registry_includes_baseboard_alias_and_thermal_stage() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Electric Baseboard").is_some());

        let eq = registry
            .create("Electric Baseboard", config(5_000.0))
            .unwrap();
        assert_eq!(eq.descriptor().stage, ExecutionStage::Thermal);
    }

    #[test]
    fn unity_dse_ideal_capacity_preserves_baseboard_output_bits() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 1_500.0,
            degraded: false,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            ports.thermal[0].sensible_gain_w.to_bits(),
            1_500.0f64.to_bits(),
            "unity-DSE IdealCapacity must preserve the requested output bit-identically"
        );
    }

    /// An arrived zero ideal request holds the baseboard off: the preview
    /// reports no call and the committed step delivers no heat, while a
    /// positive request keeps the preview and the committed delivery in step.
    #[test]
    fn zero_ideal_request_holds_off_baseboard_preview_and_step() {
        let cfg = config(3_000.0);
        let environment = env(18.0);
        for (request_w, expected_call) in [(0.0, false), (1_500.0, true)] {
            let mut eq = ElectricBaseboard::new(cfg.clone());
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
                "request {request_w} W preview"
            );
            eq.update_control(&environment);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&environment, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(
                ports.thermal[0].sensible_gain_w > 0.0,
                expected_call,
                "request {request_w} W stepped delivery"
            );
        }
    }

    /// A forced `Heating` override re-arms full duty in the committing control
    /// pass, so the preview keeps reporting a call beside an arrived zero
    /// request and the step delivers at full rated output.
    #[test]
    fn forced_heating_override_keeps_baseboard_call_beside_zero_ideal_request() {
        let cfg = config(3_000.0);
        let environment = env(18.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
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
            "the forced heating override keeps the baseboard call active"
        );
        assert_eq!(eq.update_control(&environment), OperatingMode::Heating);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            (ports.thermal[0].sensible_gain_w - 3_000.0).abs() < 1e-9,
            "the forced heating commit must deliver rated output, got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// Run one minute-long step of an electric baseboard configured with the
    /// given HPXML load fraction.
    fn run_baseboard_step(fraction_load_served: Option<f64>) -> (ElectricBaseboard, PortSlots) {
        let cfg = EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: Some(1),
                capacity_w: 3_000.0,
                fraction_load_served,
                ..ElectricBaseboardConfig::default()
            },
        )
        .unwrap();
        let env = env(18.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (eq, ports)
    }

    /// The declared load fraction no longer scales an electric baseboard's
    /// delivered heat or element draw: a positive fraction delivers the same
    /// output as the full-fraction reference, and a zero fraction delivers
    /// and meters nothing.
    #[test]
    fn baseboard_load_fraction_does_not_scale_delivery_or_metering() {
        let (full, full_ports) = run_baseboard_step(Some(1.0));
        let (half, half_ports) = run_baseboard_step(Some(0.5));
        let (zero, zero_ports) = run_baseboard_step(Some(0.0));

        for (label, key) in [
            ("thermal", tk::THERMAL_OUTPUT_W),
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
            (half_ports.electrical.net_active_w() - full_ports.electrical.net_active_w()).abs()
                < 1e-6,
            "load fraction 0.5 must not scale the electrical port"
        );
        assert_eq!(zero_ports.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(zero_ports.electrical.net_active_w(), 0.0);
    }

    /// A configured zero-service unit cannot be re-armed by a forced-heating
    /// override: the static fraction is a fail-closed boundary, not a duty scale.
    #[test]
    fn zero_fraction_forced_heating_stays_in_standby_without_delivery_or_draw() {
        let cfg = EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: Some(1),
                capacity_w: 3_000.0,
                fraction_load_served: Some(0.0),
                ..ElectricBaseboardConfig::default()
            },
        )
        .unwrap();
        let env = env(18.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        })
        .unwrap();

        assert_eq!(eq.update_control(&env), OperatingMode::Standby);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(ports.electrical.net_active_w(), 0.0);
    }

    /// The transient ideal request is consumed by a successful step and is
    /// cleared on the early control-error exit, checkpoint restore, and the
    /// warm-up stochastic reset.
    #[test]
    fn baseboard_ideal_request_clears_on_step_error_restore_and_reset() {
        let environment = env(18.0);
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();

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
        Equipment::reset_stochastic_state(&mut eq);
        assert!(
            eq.hvac.runtime.ideal_capacity_request_w.is_none(),
            "the warm-up reset must clear the ideal request"
        );
    }

    #[test]
    fn dr_normal_clears_setpoint_curtailment() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();

        // Set a heating setpoint so the base is known.
        eq.apply_control_unchecked(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();

        // Apply DR High: -2°C setpoint offset.
        eq.apply_control_unchecked(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(3600.0),
        })
        .unwrap();

        // DR offset must be applied in runtime state.
        eq.update_control(&env);
        assert!(
            (eq.hvac.runtime.dr_setpoint_offset_c + 2.0).abs() < 1e-9,
            "DR High must set dr_setpoint_offset_c to -2.0, got {}",
            eq.hvac.runtime.dr_setpoint_offset_c
        );

        // Revert to DR Normal: offset must be cleared.
        eq.apply_control_unchecked(&ControlSignal::DemandResponse {
            level: DRLevel::Normal,
            duration_s: None,
        })
        .unwrap();
        eq.update_control(&env);
        assert!(
            eq.hvac.runtime.dr_setpoint_offset_c.abs() < 1e-9,
            "DR Normal must clear dr_setpoint_offset_c, got {}",
            eq.hvac.runtime.dr_setpoint_offset_c
        );

        // Verify the effective setpoint is unaffected (no runtime_setpoints pollution).
        let sp = eq.hvac.effective_setpoints();
        assert!(
            (sp.heating_c - 21.0).abs() < 1e-9,
            "heating setpoint must be 21.0 after DR Normal, got {:.3}",
            sp.heating_c
        );
    }

    #[test]
    fn can_accept_mode_override_and_demand_response() {
        let cfg = config(3_000.0);
        let eq = ElectricBaseboard::new(cfg);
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
    fn mode_override_off_forces_equipment_off() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0); // below setpoint → thermostat would heat
        eq.init(&cfg, &env).unwrap();

        // Force off via ModeOverride
        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();

        let mode = eq.update_control(&env);
        assert_eq!(mode, OperatingMode::Off);

        // Verify no heating output
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "ModeOverride Off must prevent heating"
        );
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the baseboard back to its own thermostat. The shared
    /// simple-heating override arm covers the furnace and boiler classes
    /// the same way.
    #[test]
    fn mode_release_returns_the_unit_to_its_own_thermostat() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0); // below setpoint → thermostat would heat
        eq.init(&cfg, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Off);

        eq.apply_control_unchecked(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        let mode = eq.update_control(&env);
        assert_eq!(
            mode,
            OperatingMode::Heating,
            "the release must return the unit to its own thermostat"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w > 0.0,
            "the released unit must deliver per the thermostat again"
        );
    }

    #[test]
    fn demand_response_curtails_heating() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0); // below setpoint → thermostat would normally heat
        eq.init(&cfg, &env).unwrap();

        // Apply DemandResponse High: -2°C setpoint offset
        eq.apply_control_unchecked(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(3600.0),
        })
        .unwrap();

        // GridEmergency fully prevents heating
        let mut eq_emerg = ElectricBaseboard::new(cfg.clone());
        eq_emerg.init(&cfg, &env).unwrap();
        eq_emerg
            .apply_control_unchecked(&ControlSignal::DemandResponse {
                level: DRLevel::GridEmergency,
                duration_s: Some(3600.0),
            })
            .unwrap();

        let mode_emerg = eq_emerg.update_control(&env);
        assert_eq!(
            mode_emerg,
            OperatingMode::Off,
            "GridEmergency must force equipment off"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq_emerg
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w < 1e-9,
            "GridEmergency must prevent heating"
        );
    }

    #[test]
    fn electric_baseboard_reactive_power_is_some_zero_at_unity_pf() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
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

    /// A resistance element with `eir > 1` draws more electrical input than the
    /// heat it delivers: the step's electrical load is exactly the delivered
    /// thermal output times the configured EIR.
    #[test]
    fn electric_baseboard_electrical_input_is_thermal_output_times_eir() {
        let eir = 1.5_f64;
        let cfg = EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: Some(1),
                capacity_w: 3_000.0,
                eir,
                ..ElectricBaseboardConfig::default()
            },
        )
        .unwrap();
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let thermal = ports.thermal[0].sensible_gain_w;
        let electric = ports.electrical.load_power_w;
        assert!(thermal > 0.0, "the unit must deliver heat");
        assert!(
            (electric - thermal * eir).abs() < 1e-9,
            "electrical input must be thermal output times eir: {electric} != {thermal} * {eir}"
        );
    }

    #[test]
    fn zero_capacity_dispatch_reconciles_heating_to_standby() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 0.0,
            degraded: false,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let co = eq.core_output();
        assert_eq!(
            co.state.operating_mode,
            Some(OperatingMode::Standby),
            "zero-capacity ideal dispatch must reconcile Heating→Standby"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("validate_core_contract");
    }

    #[test]
    fn electric_baseboard_real_power_follows_the_row_and_reactive_follows_pf() {
        let cfg_pf = config(3_000.0);
        let mut cfg_nopf = config(3_000.0);
        cfg_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let env_base = env(18.0);
        let mut eq_pf = ElectricBaseboard::new(cfg_pf.clone());
        let mut eq_nopf = ElectricBaseboard::new(cfg_nopf.clone());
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
            // At the reference voltage the row's multiplier is exactly 1.0
            // and the twins agree bitwise; off nominal the pf twin's draw
            // and delivered heat follow its row's deep-sag form (the
            // impedance share, P = V²/R) while the constant-power twin
            // stays flat.
            if *v == 1.0 {
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): at the reference voltage the twins \
                     must agree bitwise"
                );
            } else {
                let multiplier = hares_physics::zip::zip_defaults_for_class("Electric Baseboard")
                    .expect("class row")
                    .deep_sag_real_multiplier(*v, false);
                let expected = ports_nopf.electrical.load_power_w * multiplier;
                assert!(
                    (ports_pf.electrical.load_power_w - expected).abs() < 1e-9,
                    "step {i} (v={v}): the row's twin must draw {expected} W \
                     (the row's deep-sag form), got {} W",
                    ports_pf.electrical.load_power_w
                );
            }
            assert_eq!(ports_nopf.electrical.reactive_power_var, 0.0);
        }
    }

    #[test]
    fn electric_baseboard_ebm_efficiency_matches_inverse_eir_after_init() {
        // EIR=1.5 → EBM COP = 1/1.5.
        // Verifies that ElectricBaseboard::init() populates eir_by_stage with
        // the configured EIR so the EBM uses the correct value, not the
        // empty-vec fallback of 1.0.
        let cfg = EquipmentConfig::from_typed(
            "BB".to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: Some(1),
                capacity_w: 3_000.0,
                eir: 1.5,
                ..ElectricBaseboardConfig::default()
            },
        )
        .unwrap();
        let mut eq = ElectricBaseboard::new(cfg.clone());
        let env = env(18.0);
        eq.init(&cfg, &env).unwrap();
        eq.hvac.config.zone_capacitance_j_per_k = 7200000.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let expected_efficiency = 1.0 / 1.5;
        let actual = eq.telemetry().get(tk::EBM_EFFICIENCY).unwrap();
        assert!(
            (actual - expected_efficiency).abs() < 1e-9,
            "ElectricBaseboard EBM efficiency should be 1/1.5 = {expected_efficiency}, got {actual}"
        );
    }

    /// A non-positive `eir` fails the electric baseboard init closed through
    /// the typed config validator, naming the field, rather than reaching
    /// physics.
    #[test]
    fn electric_baseboard_init_rejects_non_positive_eir() {
        for eir in [0.0_f64, -1.0] {
            let cfg = EquipmentConfig::from_typed(
                "BB".to_string(),
                "Electric Baseboard".to_string(),
                ElectricBaseboardConfig {
                    zone_id: Some(1),
                    capacity_w: 3_000.0,
                    eir,
                    ..ElectricBaseboardConfig::default()
                },
            )
            .unwrap();
            let mut eq = ElectricBaseboard::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(18.0))
                .expect_err("a non-positive eir must fail init");
            assert!(
                err.to_string().contains("eir"),
                "the error names eir: {err}"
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

    /// Preparation resolves the schedule setpoints the solver's pre-dispatch
    /// `ideal_target()` reads, once per timestep, and the safety cutoff skips
    /// the read entirely.
    #[test]
    fn electric_baseboard_prepare_control_resolves_the_schedule_once_and_skips_the_safety_cutoff() {
        let normal = env(18.0);
        let cfg = config(3_000.0);
        let mut e = normal.clone();
        e.time_res = ChronoDuration::seconds(900);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });

        eq.prepare_control(&e);
        eq.prepare_control(&e);
        assert_eq!(
            shared_source_cursor(&eq.hvac.thermostat_fsm.heating_setpoint_source),
            1,
            "a repeated preparation at the same timestep must not re-read the schedule"
        );
        assert_eq!(eq.ideal_target().map(|(_, sp)| sp), Some(21.0));

        // Preparation skips the schedule read on the safety cutoff, while the
        // committing shortcut resolves the current schedule tier once (parking
        // the read error for `step()`).
        let hot = env(36.0);
        let mut cutoff_eq = ElectricBaseboard::new(cfg.clone());
        cutoff_eq.init(&cfg, &normal).unwrap();
        cutoff_eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(Vec::<f64>::new()),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });
        cutoff_eq.prepare_control(&hot);
        assert!(!cutoff_eq.hvac.has_control_error());
        assert_eq!(
            shared_source_cursor(&cutoff_eq.hvac.thermostat_fsm.heating_setpoint_source),
            0,
            "preparation must leave the schedule source unread on the safety cutoff"
        );
        assert_eq!(cutoff_eq.update_control(&hot), OperatingMode::Off);
        assert!(cutoff_eq.hvac.has_control_error());
        assert_eq!(
            shared_source_cursor(&cutoff_eq.hvac.thermostat_fsm.heating_setpoint_source),
            0
        );
    }

    /// A schedule read error in preparation fails the committing pass closed:
    /// it returns Off without re-reading the schedule or moving the FSM.
    #[test]
    fn electric_baseboard_control_error_in_prepare_control_fails_the_commit_closed() {
        let cfg = config(3_000.0);
        let e = env(18.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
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
        assert!(eq.hvac.has_control_error());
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
        let cfg = config(3_000.0);
        let e = env(18.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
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
            "fixture must resolve the initial schedule"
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
            "the forced-off commit must not leave a reusable marker"
        );
    }

    /// Restoring a checkpoint replaces the run's transient control state, so
    /// an unconsumed preparation error from the replaced run must not force
    /// the restored baseboard off.
    #[test]
    fn checkpoint_restore_drops_a_parked_preparation_error() {
        let cfg = config(3_000.0);
        let e = env(18.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        let checkpoint = eq.save_state().unwrap();
        eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(Vec::<f64>::new()),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });
        eq.prepare_control(&e);
        assert!(eq.hvac.has_control_error());

        eq.load_state(&checkpoint).unwrap();
        eq.hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        assert!(
            !eq.hvac.has_control_error(),
            "restore must drop the replaced run's error"
        );
        assert_eq!(
            eq.update_control(&e),
            OperatingMode::Heating,
            "the restored unit resumes ordinary control"
        );
    }

    #[test]
    fn checkpoint_version_is_pinned_at_four() {
        assert_eq!(<ElectricBaseboard as Equipment>::checkpoint_version(), 4);
        assert_eq!(BASEBOARD_CHECKPOINT_VERSION, 4);
    }

    fn corrupt_baseboard_checkpoint(
        source: &ElectricBaseboard,
        valid: &[u8],
        mutate: impl FnOnce(&mut BaseboardState),
    ) -> Vec<u8> {
        let mut state: BaseboardState = load_versioned(
            valid,
            BASEBOARD_CHECKPOINT_VERSION,
            "Baseboard",
            source.descriptor().id,
        )
        .unwrap();
        mutate(&mut state);
        try_save_versioned(&state, BASEBOARD_CHECKPOINT_VERSION, "Baseboard").unwrap()
    }

    #[test]
    fn corrupt_checkpoint_is_rejected_without_mutating_state() {
        let cfg = config(3_000.0);
        let env = env(18.0);
        let mut source = ElectricBaseboard::new(cfg.clone());
        source.init(&cfg, &env).unwrap();
        let valid = source.save_state().unwrap();

        let corrupt = vec![
            (
                "configured band out of range",
                corrupt_baseboard_checkpoint(&source, &valid, |state| {
                    state.controller =
                        HvacControllerSnapshot::new(state.controller.metadata(), 0.0);
                    state.thermostat_hysteresis_c = 0.0;
                }),
            ),
            (
                "runtime event band out of range",
                corrupt_baseboard_checkpoint(&source, &valid, |state| {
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
                corrupt_baseboard_checkpoint(&source, &valid, |state| {
                    state.runtime_setpoints = None;
                    state.thermostat_hysteresis_c = 1.5;
                }),
            ),
            (
                "non-finite demand-response duration",
                corrupt_baseboard_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(f64::NAN);
                }),
            ),
            (
                "non-positive demand-response duration",
                corrupt_baseboard_checkpoint(&source, &valid, |state| {
                    state.dr_duration_remaining_s = Some(0.0);
                }),
            ),
        ];

        let mut target = ElectricBaseboard::new(cfg.clone());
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
        let before_state = target.save_state().unwrap();
        let before_hvac = target.hvac.clone();
        let before_core = target.core_output().clone();
        let before_telemetry = target.telemetry().clone();
        let before_controller = target.hvac_controller();
        let before_mode_override = target.mode_override;
        let before_dr_level = target.dr_level;
        let before_dr_duration = target.dr_duration_remaining_s;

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
            assert_eq!(target.hvac, before_hvac, "{label}");
            assert_eq!(*target.core_output(), before_core, "{label}");
            assert_eq!(*target.telemetry(), before_telemetry, "{label}");
            assert_eq!(target.hvac_controller(), before_controller, "{label}");
            assert_eq!(target.mode_override, before_mode_override, "{label}");
            assert_eq!(target.dr_level, before_dr_level, "{label}");
            assert_eq!(
                target.dr_duration_remaining_s, before_dr_duration,
                "{label}"
            );
        }
    }

    #[test]
    fn electric_baseboard_rejects_live_duct_sealing() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &env(18.0)).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            &mut eq,
            "electric baseboard",
        );
    }

    #[test]
    fn ductless_baseboard_reports_none_duct_distribution() {
        let cfg = config(3_000.0);
        let mut eq = ElectricBaseboard::new(cfg.clone());
        eq.init(&cfg, &env(18.0)).unwrap();
        assert!(!eq.supports_duct_sealing());
        assert_eq!(
            eq.duct_distribution(),
            None,
            "a ductless baseboard has no duct distribution and must return None"
        );
    }

    #[test]
    fn hvac_continuity_resets_baseboard_local_state_and_keeps_configured_bounds() {
        let cfg = config(3_000.0);
        let environment = env(18.0);
        let mut donor = ElectricBaseboard::new(cfg.clone());
        donor.init(&cfg, &environment).unwrap();
        donor
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: Some(1.0),
            })
            .expect("the donor accepts the event band");
        let donor_setpoints = donor.thermostat_setpoint_state();
        let state = donor
            .capture_continuity_state()
            .expect("baseboard captures continuity");

        let mut replacement = ElectricBaseboard::new(cfg.clone());
        replacement.init(&cfg, &environment).unwrap();
        replacement.hvac.thermostat_fsm.min_on_time_s = 120.0;
        replacement.hvac.thermostat_fsm.min_off_time_s = 180.0;
        replacement.hvac.thermostat_fsm.mode = ThermostatMode::Heating;
        replacement.hvac.runtime.duty_cycle = 0.8;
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
        replacement.telemetry.set(tk::PART_LOAD_RATIO, 0.4);
        replacement.core_output.state.operating_mode = Some(OperatingMode::Heating);

        replacement
            .apply_continuity_state(&state)
            .expect("compatible continuity applies");

        assert_eq!(
            replacement.hvac.thermostat_fsm.mode,
            ThermostatMode::Deadband
        );
        assert_eq!(replacement.hvac.thermostat_fsm.min_on_time_s, 120.0);
        assert_eq!(replacement.hvac.thermostat_fsm.min_off_time_s, 180.0);
        assert_eq!(replacement.thermostat_setpoint_state(), donor_setpoints);
        assert_eq!(replacement.hvac.runtime.duty_cycle, 0.0);
        assert_eq!(replacement.hvac.control.max_capacity_fraction, 1.0);
        assert_eq!(replacement.operating_mode, OperatingMode::Off);
        assert_eq!(replacement.run_time_s, 0.0);
        assert!(!replacement.use_ideal);
        assert_eq!(replacement.mode_override, None);
        assert_eq!(replacement.dr_level, DRLevel::Normal);
        assert_eq!(replacement.dr_duration_remaining_s, None);
        assert_eq!(
            replacement.core_output.state.operating_mode,
            Some(OperatingMode::Off)
        );
        assert_eq!(replacement.core_output.state.setpoint_c, Some(21.0));
        assert_eq!(replacement.telemetry.get(tk::ELECTRIC_KW), Some(0.0));
        assert_eq!(
            replacement.telemetry.get(tk::OPERATING_MODE),
            Some(OperatingMode::Off.as_code())
        );
        assert_eq!(replacement.telemetry.get(tk::PART_LOAD_RATIO), Some(0.0));
        assert_eq!(
            replacement.telemetry.get(tk::HEATING_SETPOINT_C),
            Some(21.0)
        );
        hares_types::validate_core_contract(
            replacement.descriptor(),
            replacement.core_output(),
            &mut Vec::new(),
        )
        .expect("the reset immediate core output satisfies its contract");
    }
}
