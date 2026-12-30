//! The dwelling tests' shared equipment double: a controllable stub the
//! dispatcher, roster, and step tests register and dispatch against.

use std::borrow::Cow;

use hares_equipment::{Equipment, EquipmentConfig, ThermostatSetpointState};
use hares_types::{
    ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, DRLevel, ElectricalService,
    EndUse, EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, OperatingMode,
    PortDeclaration, PortSlots, ResolvedHvacController, Telemetry, TelemetryField, ThermostatAxes,
    ZoneId, telemetry_keys as tk,
};

pub(super) struct TestEquipment {
    pub(super) descriptor: EquipmentDescriptor,
    pub(super) telemetry: Telemetry,
    pub(super) last_power_kw: f64,
    pub(super) last_soc_target: f64,
    pub(super) last_dr_level: Option<DRLevel>,
    pub(super) core_output: CoreOutput,
    pub(super) initialized: bool,
    /// The electrical service handed over by `set_electrical_service`, and
    /// the value `init` observed, so a test can assert the service reached
    /// the equipment before initialization.
    pub(super) electrical_service: Option<ElectricalService>,
    pub(super) service_at_init: Option<ElectricalService>,
    /// The thermostat axes this stub serves (its binding test's input), and
    /// the setpoint state it reports: the stub's stand-in for a real HVAC
    /// unit's typed inspection surface.
    pub(super) thermostat_axes: Option<ThermostatAxes>,
    pub(super) thermostat_setpoint_state: Option<ThermostatSetpointState>,
    /// Optional HVAC controller metadata for dispatch tests covering the
    /// remote demand-response addressability contract.
    pub(super) hvac_controller: Option<ResolvedHvacController>,
    /// Optional multi-zone HVAC service for zone-scoped dispatch tests.
    pub(super) served_hvac_zones: Option<&'static [ZoneId]>,
}

impl TestEquipment {
    pub(super) fn new(name: &str, capabilities: ControlCapabilities) -> Self {
        Self {
            descriptor: EquipmentDescriptor {
                // Unassigned sentinel: when this stub joins a dwelling
                // through `add_equipment`, the dwelling auto-assigns its
                // never-reused id — the same path every Python-side
                // `add_*` equipment takes. A hard-coded explicit id
                // would collide with the dwelling's assembly-assigned
                // ids (they start at 1).
                id: EquipmentId(0),
                name: name.to_string(),
                end_use: EndUse::OTHER,
                equipment_type: Cow::Borrowed("TestEquipment"),
                zone: Some(ZoneId(1)),
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: capabilities,
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: vec![
                    TelemetryField::power_kw(tk::LAST_POWER_KW, "last applied power"),
                    TelemetryField::ratio(tk::LAST_SOC_TARGET, "last applied SOC target"),
                    TelemetryField::ratio("last_dr_level", "last applied DR level"),
                ],
                zone_type: None,
            },
            telemetry: Telemetry::with_capacity(3),
            last_power_kw: 0.0,
            last_soc_target: 0.0,
            last_dr_level: None,
            core_output: CoreOutput::default(),
            initialized: false,
            electrical_service: None,
            service_at_init: None,
            thermostat_axes: None,
            thermostat_setpoint_state: None,
            hvac_controller: None,
            served_hvac_zones: None,
        }
    }
}

impl Equipment for TestEquipment {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(
        &mut self,
        id: EquipmentId,
    ) -> std::result::Result<(), hares_types::HaresError> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &[]
    }

    fn init(
        &mut self,
        _config: &EquipmentConfig,
        _env: &hares_types::EnvironmentState,
    ) -> std::result::Result<(), hares_types::HaresError> {
        // The service the dwelling handed over before this call: recorded
        // here so a test can assert the injection order.
        self.service_at_init = self.electrical_service;
        self.telemetry.insert(tk::LAST_POWER_KW, self.last_power_kw);
        self.telemetry
            .insert(tk::LAST_SOC_TARGET, self.last_soc_target);
        Ok(())
    }

    fn set_electrical_service(&mut self, service: ElectricalService) {
        self.electrical_service = Some(service);
    }

    fn thermostat_axes(&self) -> Option<ThermostatAxes> {
        self.thermostat_axes
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        self.thermostat_setpoint_state
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        self.hvac_controller
    }

    fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
        OperatingMode::Off
    }

    fn step(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _dt: std::time::Duration,
        _ports: &mut PortSlots,
    ) -> std::result::Result<(), hares_types::HaresError> {
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
        Ok(vec![])
    }

    fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), hares_types::HaresError> {
        Ok(())
    }

    fn apply_signal(
        &mut self,
        signal: &ControlSignal,
    ) -> std::result::Result<(), hares_types::HaresError> {
        match signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                self.last_power_kw = *active_power_w;
                self.telemetry.insert(tk::LAST_POWER_KW, self.last_power_kw);
            }
            ControlSignal::SOCTarget { target_soc, .. } => {
                self.last_soc_target = *target_soc;
                self.telemetry
                    .insert(tk::LAST_SOC_TARGET, self.last_soc_target);
            }
            ControlSignal::DemandResponse { level, .. } => {
                self.last_dr_level = Some(*level);
                self.telemetry.insert("last_dr_level", *level as u8 as f64);
            }
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c: Some(setpoint_c),
                ..
            } => {
                self.telemetry
                    .insert(format!("zone_{}_heating_setpoint_c", zone.0), *setpoint_c);
            }
            _ => {}
        }
        Ok(())
    }

    fn serves_hvac_zone(&self, zone: ZoneId) -> bool {
        self.served_hvac_zones.map_or_else(
            || self.descriptor.zone == Some(zone) && self.descriptor.end_use.is_hvac(),
            |zones| zones.contains(&zone),
        )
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
