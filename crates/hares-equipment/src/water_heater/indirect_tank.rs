//! Indirect tank water heater model (combi boiler + storage tank).
//!
//! The indirect tank is a DHW storage tank heated by a boiler's hydronic loop
//! via an internal heat exchanger (HX). It has no internal heat source —
//! a separate boiler provides primary energy. The tank reads boiler loop
//! supply temperature from the FLUID domain, computes HX heat transfer, and
//! writes a cooler return temperature back to the boiler loop.
//!
//! HPXML `WaterHeatingType = "space-heating boiler with storage tank"`

use std::borrow::Cow;
use std::time::Duration;

use chrono::Timelike;
use hares_physics::constants::cp_j_kg_k;
use hares_physics::water_density_kg_m3;
use hares_types::{
    ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput, CorePerformance,
    CoreState, DRLevel, EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage,
    FluidNodeId, FluidType, FuelType, HaresError, HeatTransferDirection, LoopId, OperatingMode,
    PortContribution, PortDeclaration, PortSlots, ScheduleSource, ScheduleSourceState, Telemetry,
    TelemetryField, TelemetrySlotCache, ThermalCategory, UsageGroup, Warning,
    demand_response_command, telemetry_keys as tk, validate_usage_multiplier,
};
use serde::{Deserialize, Serialize};

use crate::schedule_helpers::{capture_schedule_source_state, restore_optional_source};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

use super::siting::{self, Siting};
use super::tank::{StratifiedTank, StratifiedTankConfig, TemperedDrawConfig, TemperedDrawInputs};
use super::{
    hysteresis_call, parse_usize, resolve_storage_step_inputs, restored_tank_deadband_c,
    step_setpoint_c, tank_thermostat_update, weighted_average_tank_temp,
};
use crate::config::{constructor_equipment_id, equipment_id_from_config};

use super::wh_config::IndirectTankConfig;
use super::{
    DEFAULT_CONDUCTIVITY_W_M_K, DEFAULT_MAX_TANK_TEMP_C, DEFAULT_SETPOINT_C,
    DEFAULT_TANK_DIAMETER_M, DEFAULT_TANK_HEIGHT_M, DEFAULT_TANK_VOLUME_M3, DEFAULT_UA_W_PER_K,
};

/// Version of the indirect tank's postcard checkpoint format. v1 was the
/// implicit trait default (no override); v2 carries the draw, mains and
/// appliance schedule sources' positions; v3 carries the latched runtime
/// usage multiplier.
const INDIRECT_TANK_CHECKPOINT_VERSION: u32 = 3;
/// Default HX UA coefficient [W/K] for a copper-coil heat exchanger
/// in a 50-gal indirect tank.
const DEFAULT_HX_UA_W_PER_K: f64 = 150.0;
const DEFAULT_DEADBAND_C: f64 = 5.555_555_556; // 10°F
/// Default boiler loop assumed flow rate [kg/s].
/// Typical residential hydronic loop: Grundfos UPS15-58 on speed 1 ≈ 6 GPM (0.38 kg/s)
/// for a 10 ft head. We use 0.1 kg/s as a conservative low-flow default
/// that produces safe (large ΔT) return temperature estimates when actual
/// boiler flow is unknown.
const DEFAULT_BOILER_LOOP_FLOW_RATE_KG_S: f64 = 0.1;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct IndirectTankState {
    setpoint_c: f64,
    target_setpoint_c: f64,
    deadband_c: f64,
    boiler_loop_id: LoopId,
    hx_ua_w_per_k: f64,
    boiler_loop_flow_rate_kg_s: f64,
    heating_on: bool,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    tank_state: Vec<u8>,
    tank_avg_temp_c: f64,
    hx_power_w: f64,
    draw_flow_rate_kg_s: f64,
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

pub struct IndirectTank {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    tank: StratifiedTank,
    boiler_loop_id: LoopId,
    hx_ua_w_per_k: f64,
    setpoint_c: f64,
    deadband_c: f64,
    /// The configured setpoint and deadband, which the release form restores.
    configured_setpoint_c: f64,
    configured_deadband_c: f64,
    max_tank_temp_c: f64,
    heating_on: bool,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    fluid_type: FluidType,
    mains_temp_c: f64,
    draw_flow_rate_kg_s: f64,
    draw_l_per_min_source: Option<ScheduleSource>,
    mains_temp_c_source: Option<ScheduleSource>,
    /// The wet appliances' untempered draw [kg/s], from its schedule column.
    appliance_draw_source: Option<ScheduleSource>,
    target_setpoint_c: f64,
    fixture_delivery_temp_c: f64,
    hot_draw_temp_c: Option<f64>,
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    dr_level: DRLevel,
    boiler_loop_flow_rate_kg_s: f64,
    ctrl_load_fraction: f64,
    /// Latched runtime DHW usage multiplier (default 1.0).
    runtime_usage_multiplier: f64,
    /// The zone or no-zone location the tank sits in, resolved at init.
    siting: Siting,
    /// Tracks hourly/daily draw volumes for observer capture and invariant checks.
    draw_tracker: super::DrawVolumeTracker,
    /// Runtime warnings raised by continuity application, drained by the
    /// dwelling at replacement commit. Never checkpointed.
    warnings: Vec<Warning>,
    telemetry_caches: IndirectTankTelemetryCaches,
}

/// Slot caches for the indirect tank's per-step telemetry writes, so a
/// steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct IndirectTankTelemetryCaches {
    tank_avg_temp_c: TelemetrySlotCache,
    electric_kw: TelemetrySlotCache,
    electric_power_w: TelemetrySlotCache,
    draw_flow_rate_kg_s: TelemetrySlotCache,
    unmet_load_w: TelemetrySlotCache,
    outlet_temp_c: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
}

impl IndirectTank {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let siting = Siting::from_constructor_config(&config);
        // Pre-init placeholder: init requires the config's boiler loop id
        // (the allocator's assignment) and re-declares the ports from it.
        let boiler_loop_id =
            crate::hvac::helpers::loop_id_from_config(&config, &["boiler_loop_id", "loop_id"])
                .unwrap_or_default();
        let n_nodes = parse_usize(config.get_f64("tank_nodes"))
            .unwrap_or(6)
            .clamp(1, 12);

        let tank = StratifiedTank::new(StratifiedTankConfig {
            n_nodes,
            height_m: DEFAULT_TANK_HEIGHT_M,
            diameter_m: DEFAULT_TANK_DIAMETER_M,
            ua_w_per_k: DEFAULT_UA_W_PER_K,
            conductivity_w_m_k: DEFAULT_CONDUCTIVITY_W_M_K,
            initial_temp_c: DEFAULT_SETPOINT_C,
            element_nodes: [None, None],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })
        .expect("default indirect-tank config must be valid");

        let fields = telemetry_fields(n_nodes);
        let mut telemetry = default_telemetry();
        tank.register_node_telemetry(&mut telemetry);

        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::WATER_HEATING,
                equipment_type: Cow::Borrowed("Indirect Tank"),
                zone: siting.zone(),
                fuel: FuelType::Electric,
                stage: ExecutionStage::Thermal,
                control_capabilities: ControlCapabilities::THERMAL_SETPOINT
                    | ControlCapabilities::DUTY_CYCLE
                    | ControlCapabilities::MODE_OVERRIDE
                    | ControlCapabilities::LOAD_FRACTION
                    | ControlCapabilities::DEMAND_RESPONSE
                    | ControlCapabilities::USAGE_MULTIPLIER,
                core_capabilities: CoreCapabilities::HAS_MODE | CoreCapabilities::THERMAL,
                telemetry_fields: fields,
                zone_type: None,
            },
            ports: siting::storage_ports(&[], &siting, boiler_loop_id),
            telemetry,
            core_output: CoreOutput::default(),
            tank,
            boiler_loop_id,
            hx_ua_w_per_k: DEFAULT_HX_UA_W_PER_K,
            setpoint_c: DEFAULT_SETPOINT_C,
            deadband_c: DEFAULT_DEADBAND_C,
            configured_setpoint_c: DEFAULT_SETPOINT_C,
            configured_deadband_c: DEFAULT_DEADBAND_C,
            max_tank_temp_c: DEFAULT_MAX_TANK_TEMP_C,
            heating_on: false,
            duty_cycle: 1.0,
            mode_override: None,
            fluid_type: FluidType::Water,
            mains_temp_c: 10.0,
            draw_flow_rate_kg_s: 0.0,
            draw_l_per_min_source: None,
            mains_temp_c_source: None,
            appliance_draw_source: None,
            target_setpoint_c: DEFAULT_SETPOINT_C,
            fixture_delivery_temp_c: super::DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            hot_draw_temp_c: None,
            dr_setpoint_offset_c: 0.0,
            dr_load_fraction: 1.0,
            dr_duration_remaining_s: None,
            dr_level: DRLevel::Normal,
            boiler_loop_flow_rate_kg_s: DEFAULT_BOILER_LOOP_FLOW_RATE_KG_S,
            ctrl_load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            siting,
            draw_tracker: super::DrawVolumeTracker::new(),
            warnings: Vec::new(),
            telemetry_caches: IndirectTankTelemetryCaches::default(),
        }
    }

    fn effective_setpoint_c(&self, env: &EnvironmentState) -> f64 {
        // The freeze protection: a period zeroing the water_heater row
        // holds the tank at 2 C, not off, so standby losses continue.
        step_setpoint_c(env, self.setpoint_c + self.dr_setpoint_offset_c)
    }

    fn bottom_temp_c(&self) -> f64 {
        let temps = self.tank.node_temps();
        let n = temps.len();
        if n >= 3 {
            (temps[n - 1] + temps[n - 2]) * 0.5
        } else {
            temps[0]
        }
    }

    fn read_boiler_supply_temp_c(&self, ports: &PortSlots) -> f64 {
        ports
            .fluid
            .iter()
            .find(|acc| acc.loop_id == self.boiler_loop_id)
            .map(|acc| acc.mean_supply_temp_c)
            .unwrap_or(0.0)
    }
}

impl IndirectTank {
    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        self.warnings.clear();
        let c = config.require_typed::<IndirectTankConfig>("Indirect Tank")?;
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
        // assignment): an init without one cannot declare the boiler's
        // hydronic loop, and loop 0 is the unassigned sentinel, not a loop.
        self.boiler_loop_id =
            crate::hvac::helpers::require_loop_id(c.boiler_loop_id, "Indirect Tank", &config.name)?;
        self.ports = siting::storage_ports(&[], &self.siting, self.boiler_loop_id);

        let tank_volume_m3 = c.tank_volume_m3.unwrap_or(DEFAULT_TANK_VOLUME_M3);
        let height_m = c.tank_height_m.unwrap_or(DEFAULT_TANK_HEIGHT_M).max(0.2);
        let diameter_m = (4.0 * tank_volume_m3 / (std::f64::consts::PI * height_m))
            .max(1e-6)
            .sqrt();
        let n_nodes = usize::from(c.tank_nodes.unwrap_or(6).max(1));

        self.tank = StratifiedTank::new(StratifiedTankConfig {
            n_nodes,
            height_m,
            diameter_m,
            ua_w_per_k: super::apply_jacket_r_value(
                c.ua_w_per_k.unwrap_or(DEFAULT_UA_W_PER_K),
                height_m,
                diameter_m,
                c.jacket_r_value_m2_k_w,
                super::FactorySkinInsulation::Standard,
            )?,
            conductivity_w_m_k: DEFAULT_CONDUCTIVITY_W_M_K,
            initial_temp_c: c
                .initial_tank_temp_c
                .unwrap_or(c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C)),
            element_nodes: [None, None],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })?;

        self.hx_ua_w_per_k = c.hx_ua_w_per_k.unwrap_or(DEFAULT_HX_UA_W_PER_K).max(0.0);
        self.setpoint_c = c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C);
        self.deadband_c = c.deadband_c.unwrap_or(DEFAULT_DEADBAND_C);
        self.configured_setpoint_c = self.setpoint_c;
        self.configured_deadband_c = self.deadband_c;
        self.max_tank_temp_c = c.max_tank_temp_c.unwrap_or(DEFAULT_MAX_TANK_TEMP_C);
        self.duty_cycle = 1.0;
        self.mode_override = None;
        self.heating_on = false;

        self.mains_temp_c = super::require_mains_temp_c(env, "Indirect Tank")?;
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

        self.target_setpoint_c = self.setpoint_c;
        self.fixture_delivery_temp_c = c
            .fixture_delivery_temp_c
            .unwrap_or(super::DEFAULT_FIXTURE_DELIVERY_TEMP_C);
        self.hot_draw_temp_c = c.hot_draw_temp_c;
        self.boiler_loop_flow_rate_kg_s = c
            .boiler_loop_flow_rate_kg_s
            .unwrap_or(DEFAULT_BOILER_LOOP_FLOW_RATE_KG_S);

        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.ctrl_load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;

        let fields = telemetry_fields(n_nodes);
        self.descriptor.telemetry_fields = fields;
        self.telemetry = {
            let mut t = default_telemetry();
            self.tank.register_node_telemetry(&mut t);
            t
        };
        self.core_output = CoreOutput::default();
        self.draw_tracker = super::DrawVolumeTracker::new();
        Ok(())
    }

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

impl Equipment for IndirectTank {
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

    /// v3 carries the latched runtime usage multiplier beside v2's
    /// draw, mains and appliance schedule sources' positions; a v2 blob
    /// decoded against the new shape would read a field that is not there,
    /// so the version gate rejects it.
    fn checkpoint_version() -> u32 {
        INDIRECT_TANK_CHECKPOINT_VERSION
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
        vec![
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
                "hx_ua_w_k",
                self.hx_ua_w_per_k,
                hares_types::Unit::WattPerKelvin,
            ),
        ]
    }

    fn water_heater_schedule_info(&self) -> Option<hares_types::WaterHeaterScheduleInfo> {
        Some(hares_types::WaterHeaterScheduleInfo {
            class: "Indirect Tank".to_string(),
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

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        // Safety cutout: force off if ANY node is non-finite or exceeds the
        // maximum tank temperature.
        let high_limit_tripped = self
            .tank
            .node_temps()
            .iter()
            .any(|&temp| !temp.is_finite() || temp > self.max_tank_temp_c);
        if high_limit_tripped {
            self.heating_on = false;
            return OperatingMode::Off;
        }

        if self.dr_load_fraction <= 0.0
            || matches!(self.mode_override, Some(OperatingMode::Off))
            || self.duty_cycle <= 0.0
        {
            self.heating_on = false;
            return OperatingMode::Off;
        }

        let bottom_temp = self.bottom_temp_c();
        let effective_sp = self.effective_setpoint_c(env);
        self.heating_on =
            hysteresis_call(bottom_temp, effective_sp, self.deadband_c, self.heating_on);

        if self.heating_on {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        }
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

        let mode = self.update_control(env);
        let dt_s = dt.as_secs_f64();

        let boiler_supply_c = self.read_boiler_supply_temp_c(ports);
        let bottom_tank_temp = self.bottom_temp_c();
        let delta_t_hx = (boiler_supply_c - bottom_tank_temp).max(0.0);

        let hx_power_w = if self.heating_on && delta_t_hx > 0.5 {
            let max_hx_power = self.hx_ua_w_per_k * delta_t_hx;
            max_hx_power * self.duty_cycle * self.dr_load_fraction * self.ctrl_load_fraction
        } else {
            0.0
        };

        let hx_energy_j = hx_power_w * dt_s;
        let mut heat_buf = [(0usize, 0.0f64); 1];
        let mut n_heat = 0;
        if hx_power_w > 0.0 {
            let bottom_node = self.tank.node_temps().len().saturating_sub(1);
            heat_buf[0] = (bottom_node, hx_power_w);
            n_heat = 1;
        }
        let heat_injections = &heat_buf[..n_heat];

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

        // Write boiler loop return: mass-conserving energy balance.
        let boiler_flow_kg_s = self.boiler_loop_flow_rate_kg_s;
        if hx_power_w > 0.0 {
            let return_temp_c = boiler_supply_c
                - hx_energy_j / (boiler_flow_kg_s * cp_j_kg_k(self.fluid_type) * dt_s.max(1e-6));
            let return_temp_finite = return_temp_c.max(0.0).min(boiler_supply_c);
            ports.accumulate(&PortContribution::Fluid {
                loop_id: self.boiler_loop_id,
                flow_rate_kg_s: boiler_flow_kg_s,
                supply_temp_c: boiler_supply_c,
                return_temp_c: return_temp_finite,
                fluid_type: self.fluid_type,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;
        }

        // DHW draw to distribution loop
        if total_draw_kg_s > 0.0 {
            ports.accumulate(&PortContribution::Fluid {
                loop_id: super::DHW_DEMAND_LOOP,
                flow_rate_kg_s: total_draw_kg_s,
                supply_temp_c: draw.outlet_temp_c,
                return_temp_c: mains_temp_c,
                fluid_type: self.fluid_type,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;
        }

        // Jacket loss to zone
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
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_power_w,
            tk::ELECTRIC_POWER_W,
            hx_power_w,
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
        let has_nonzero_flow = hx_power_w > 0.0;
        let mode = mode.resolve_idle(has_nonzero_flow, Some(hx_power_w.max(0.0)));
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
                electric_w: None,
                reactive_power_var: None,
                fuel_w: None,
                thermal_output_w: Some(hx_power_w.max(0.0)),
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(mode),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance {
                cop: None,
                main_power_w: None,
            },
        };
        self.core_output = core_output;
        self.ctrl_load_fraction = 1.0;

        // Advance the DR duration once per step, at the step's end: the
        // thermal pipeline calls `update_control` before the control
        // dispatch and again after it, and this unit's `step` re-runs it a
        // third time, so a countdown that lived there burned several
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

    // `resolved_zip()` keeps the default `None`: the indirect tank is heated
    // by the boiler loop and has no electric draw of its own.

    fn stored_energy_j(&self) -> Option<f64> {
        Some(self.tank.stored_energy_j())
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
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
        self.heating_on = false;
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
        self.telemetry_caches = IndirectTankTelemetryCaches::default();
        self.core_output = CoreOutput::default();
        Ok(())
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &IndirectTankState {
                setpoint_c: self.setpoint_c,
                target_setpoint_c: self.target_setpoint_c,
                deadband_c: self.deadband_c,
                boiler_loop_id: self.boiler_loop_id,
                hx_ua_w_per_k: self.hx_ua_w_per_k,
                boiler_loop_flow_rate_kg_s: self.boiler_loop_flow_rate_kg_s,
                heating_on: self.heating_on,
                duty_cycle: self.duty_cycle,
                mode_override: self.mode_override,
                tank_state: self.tank.save_state()?,
                tank_avg_temp_c: self
                    .telemetry
                    .get(tk::TANK_AVG_TEMP_C)
                    .unwrap_or(DEFAULT_SETPOINT_C),
                hx_power_w: self.telemetry.get(tk::ELECTRIC_POWER_W).unwrap_or(0.0),
                draw_flow_rate_kg_s: self.draw_flow_rate_kg_s,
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
            "IndirectTank",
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
        crate::serial::rollback_core_snapshot(state, "IndirectTank", self.descriptor().id, |snap| {
            snap.extra_none("IndirectTank", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: IndirectTankState = load_versioned(
            state,
            Self::checkpoint_version(),
            "IndirectTank",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier = super::restore_runtime_usage_multiplier(
            "IndirectTank",
            decoded.runtime_usage_multiplier,
        )?;
        self.setpoint_c = decoded.setpoint_c;
        self.target_setpoint_c = decoded.target_setpoint_c;
        self.deadband_c = restored_tank_deadband_c(decoded.deadband_c)?;
        self.boiler_loop_id = decoded.boiler_loop_id;
        self.hx_ua_w_per_k = decoded.hx_ua_w_per_k;
        self.boiler_loop_flow_rate_kg_s = decoded.boiler_loop_flow_rate_kg_s;
        self.heating_on = decoded.heating_on;
        self.duty_cycle = decoded.duty_cycle;
        self.mode_override = decoded.mode_override;
        self.tank.load_state(&decoded.tank_state)?;
        self.telemetry
            .set(tk::TANK_AVG_TEMP_C, decoded.tank_avg_temp_c);
        self.telemetry.set(tk::ELECTRIC_POWER_W, decoded.hx_power_w);
        self.draw_flow_rate_kg_s = decoded.draw_flow_rate_kg_s;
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
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal: the thermal flow from
        // the checkpointed `hx_power_w`, the mode re-derived by the step's
        // own rule (heating dispatch → `resolve_idle` on the restored
        // nonzero flow, with the thermal sign the resolver reads).
        // `CoreOutput::default()` (all fields `None`) violates the
        // capability-presence rules for the declared capabilities
        // (HAS_MODE|THERMAL) — the restore contract is that a checkpoint
        // restores a state `validate_core_contract` accepts.
        let has_nonzero_flow = decoded.hx_power_w > 0.0;
        let restored_mode = (if decoded.heating_on {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        })
        .resolve_idle(has_nonzero_flow, Some(decoded.hx_power_w.max(0.0)));
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: None,
                reactive_power_var: None,
                fuel_w: None,
                thermal_output_w: Some(decoded.hx_power_w.max(0.0)),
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
                    self.setpoint_c = sp;
                }
                self.deadband_c = update.deadband_c(self.deadband_c, self.configured_deadband_c);
            }
            ControlSignal::DutyCycle { on_fraction, .. } => {
                if !on_fraction.is_finite() || !(0.0..=1.0).contains(on_fraction) {
                    return Err(HaresError::Control(format!(
                        "invalid duty cycle for IndirectTank: {on_fraction}"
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

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Indirect Tank",
        Box::new(|config| Box::new(IndirectTank::new(config))),
    );
}

fn telemetry_fields(n_nodes: usize) -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::temp_c(
            tk::TANK_AVG_TEMP_C,
            "Volume-weighted average tank temperature",
        ),
        TelemetryField::power_kw(
            tk::ELECTRIC_KW,
            "Electric power (always 0 for indirect tank)",
        ),
        TelemetryField::power_w(tk::ELECTRIC_POWER_W, "HX heat transfer power"),
        TelemetryField::flow_mean(
            tk::DRAW_FLOW_RATE_KG_S,
            hares_types::Unit::KilogramPerSecond,
            "Total DHW draw flow rate",
        ),
        TelemetryField::power_w(tk::UNMET_LOAD_W, "Unmet DHW load"),
        TelemetryField::temp_c(tk::OUTLET_TEMP_C, "DHW outlet temperature"),
        TelemetryField::power_w(
            tk::SKIN_LOSS_W,
            "Tank jacket thermal loss to the surrounding zone or ambient location",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode (1=heating, 0=off)",
        ),
    ];
    for i in 0..n_nodes {
        fields.push(TelemetryField::temp_c_owned(
            format!("tank_node_{i}_temp_c"),
            format!("Tank node {i} temperature"),
        ));
    }
    fields
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(10);
    telemetry.insert(tk::TANK_AVG_TEMP_C, 0.0);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::ELECTRIC_POWER_W, 0.0);
    telemetry.insert(tk::DRAW_FLOW_RATE_KG_S, 0.0);
    telemetry.insert(tk::UNMET_LOAD_W, 0.0);
    telemetry.insert(tk::OUTLET_TEMP_C, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry
}

#[cfg(test)]
mod control_domain_tests {
    use super::IndirectTank;
    use super::IndirectTankConfig;
    use crate::Equipment;
    use chrono::{FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, GridState, OperatingMode, PortSlots, WeatherState,
        ZoneState,
    };
    use std::time::Duration;

    fn env() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: hares_types::ZoneId(2),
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
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn config() -> crate::EquipmentConfig {
        let cfg = IndirectTankConfig {
            equipment_id: Some(7),
            zone_id: Some(2),
            boiler_loop_id: Some(3),
            tank_volume_m3: Some(0.189),
            tank_height_m: Some(1.2),
            ua_w_per_k: Some(2.0),
            hx_ua_w_per_k: Some(150.0),
            setpoint_c: Some(51.67),
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            draw_flow_rate_kg_s: None,
            avg_water_draw_l_per_day: Some(227.0),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: Some(0.92),
            zone_type: Some("conditioned".to_string()),
            first_hour_rating_m3: Some(0.2),
            jacket_r_value_m2_k_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            boiler_loop_flow_rate_kg_s: Some(0.3),
        };
        crate::EquipmentConfig::from_typed("indirect".to_string(), "Indirect Tank".to_string(), cfg)
            .expect("typed config")
    }

    /// A typed config stripped of its boiler loop id fails init naming the
    /// equipment: the loop id is stated input (its wiring's or the loop
    /// allocator's assignment), loop 0 is the unassigned sentinel and not a
    /// loop, and no stand-in loop is stepped on. The pre-fix code accepted
    /// the absent id silently (`unwrap_or_default()`).
    #[test]
    fn init_without_a_loop_id_fails_naming_the_equipment() {
        let stripped = {
            let mut cfg = crate::config::EquipmentConfig::from_typed(
                "IHWH".to_string(),
                "Indirect Tank".to_string(),
                IndirectTankConfig {
                    boiler_loop_id: None,
                    ..config()
                        .typed::<IndirectTankConfig>()
                        .expect("the test config reads as its type")
                },
            )
            .expect("the loop-less config builds");
            cfg.name = "IHWH".to_string();
            cfg
        };
        let mut eq = IndirectTank::new(stripped.clone());
        let err = eq
            .init(&stripped, &env())
            .expect_err("a config with no loop id must fail init");
        let shown = err.to_string();
        assert!(
            shown.contains("Indirect Tank") && shown.contains("no fluid loop id"),
            "the error names the equipment and the missing loop id: {shown}"
        );
    }

    #[test]
    fn draw_volume_uses_the_post_step_tank_density() {
        use hares_types::telemetry_keys as tk;

        let mut typed = config().typed::<IndirectTankConfig>().unwrap();
        typed.setpoint_c = Some(40.0);
        typed.initial_tank_temp_c = Some(52.0);
        typed.draw_flow_rate_kg_s = Some(0.1);
        let cfg = crate::EquipmentConfig::from_typed(
            "indirect".to_string(),
            "Indirect Tank".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        eq.step(&env(), Duration::from_secs(60), &mut ports())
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
        let mut eq = IndirectTank::new(config.clone());
        let mut env = env();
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
    fn init_with_non_main_electrical_bus_fails_closed() {
        let mut cfg = config();
        cfg.electrical_bus_id = hares_types::BusId(1);
        let mut eq = IndirectTank::new(cfg.clone());
        let err = eq
            .init(&cfg, &env())
            .expect_err("an indirect tank has no electrical port and must reject a non-main bus");
        let shown = err.to_string();
        assert!(
            shown.contains("indirect") || shown.contains("Indirect"),
            "the error names the equipment: {shown}"
        );
    }

    #[test]
    fn thermal_setpoint_band_follows_the_shared_contract() {
        let cfg = config();
        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        super::super::assert_tank_thermostat_contract(
            &mut eq,
            |e| (e.setpoint_c, e.deadband_c),
            |e, db| e.deadband_c = db,
        );
    }

    /// A non-finite reading at any node trips the high-limit cutout even
    /// when every other node is below the limit.
    #[test]
    fn max_tank_temp_safety_trips_on_any_non_finite_node() {
        let mut typed = config().typed::<IndirectTankConfig>().unwrap();
        typed.initial_tank_temp_c = Some(40.0);
        typed.max_tank_temp_c = Some(60.0);
        let cfg = crate::EquipmentConfig::from_typed(
            "indirect".to_string(),
            "Indirect Tank".to_string(),
            typed,
        )
        .expect("typed config");
        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        eq.heating_on = true;
        eq.tank.node_temps_mut()[0] = f64::NAN;

        assert_eq!(
            eq.update_control(&env()),
            OperatingMode::Off,
            "a NaN beside numeric nodes must trip the high-limit cutout"
        );
        assert!(!eq.heating_on);
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the indirect tank back to its own thermostat.
    #[test]
    fn mode_release_returns_the_tank_to_its_own_thermostat() {
        let mut typed = config().typed::<IndirectTankConfig>().unwrap();
        typed.initial_tank_temp_c = Some(40.0);
        let cfg = crate::EquipmentConfig::from_typed(
            "indirect".to_string(),
            "Indirect Tank".to_string(),
            typed,
        )
        .expect("typed config");
        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env()), OperatingMode::Off);
        assert!(
            !eq.heating_on,
            "the forced-off tank must not call for boiler heat"
        );

        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        let mode = eq.update_control(&env());
        assert_eq!(
            mode,
            OperatingMode::Heating,
            "a cold tank is below the call edge: the release must let it heat again"
        );
        assert!(eq.heating_on);
    }

    /// The DR duration is a timestep's clock, not a control pass's: the
    /// thermal pipeline runs `update_control` twice per step, so a
    /// countdown that lives there burns two timesteps of the event per
    /// step. A 4-step (240 s at 60 s) GridEmergency must hold the tank off
    /// for the four steps its duration names, and the step after must
    /// hand it back to its own thermostat.
    #[test]
    fn dr_duration_advances_once_per_timestep_not_per_control_pass() {
        let mut typed = config().typed::<IndirectTankConfig>().unwrap();
        typed.initial_tank_temp_c = Some(40.0);
        let cfg = crate::EquipmentConfig::from_typed(
            "indirect".to_string(),
            "Indirect Tank".to_string(),
            typed,
        )
        .expect("typed config");
        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        eq.apply_control(&ControlSignal::DemandResponse {
            level: hares_types::DRLevel::GridEmergency,
            duration_s: Some(240.0),
        })
        .unwrap();

        // The boiler loop supplies hot water: the tank's heat exchange is
        // real whenever its own thermostat calls (the fixture's port
        // default is a cold unprimed loop).
        let hot_loop_ports = || {
            let mut p = ports();
            for acc in &mut p.fluid {
                if acc.loop_id == hares_types::LoopId(3) {
                    acc.mean_supply_temp_c = 70.0;
                }
            }
            p
        };

        for step in 0..4 {
            eq.update_control(&env());
            eq.update_control(&env());
            let mut p = hot_loop_ports();
            eq.step(&env(), Duration::from_secs(60), &mut p).unwrap();
            let mode = eq.core_output().state.operating_mode;
            assert_eq!(
                mode,
                Some(OperatingMode::Off),
                "step {step}: the event's four named steps must all hold the \
                 tank off, got {mode:?}"
            );
        }

        eq.update_control(&env());
        eq.update_control(&env());
        let mut p = hot_loop_ports();
        eq.step(&env(), Duration::from_secs(60), &mut p).unwrap();
        let mode = eq.core_output().state.operating_mode;
        assert_eq!(
            mode,
            Some(OperatingMode::Heating),
            "the event is over: the 40 C tank must heat again on the hot \
             loop, got {mode:?}"
        );
    }

    /// The central validator rejects out-of-domain setpoints and load
    /// fractions on the checked path, so the same garbage must not silently
    /// become a different constraint on the unchecked path either.
    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        let cfg = config();
        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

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

        for bad in [5.0, -0.5, f64::NAN] {
            let err = eq
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }
    }

    /// Checkpoint round-trip: the restore must publish a contract-valid
    /// `CoreOutput` — the F1 restore contract every equipment's checkpoint
    /// now carries. The indirect tank was in the round-3 triage's
    /// Shape-B enumeration (restore published `CoreOutput::default()` —
    /// every presence-required field `None` against declared
    /// HAS_MODE|THERMAL) and its restore was fixed with the class, but it
    /// was the one enumerated equipment whose sibling gate did not land
    /// with the fix — this is that gate, mirroring the twelve sibling
    /// `restored_checkpoint_output_satisfies_the_core_contract` gates.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = config();
        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        let mut p = ports();
        eq.step(&env(), Duration::from_secs(60), &mut p).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = IndirectTank::new(cfg);
        restored.init(&config(), &env()).unwrap();
        restored.load_state(&state).unwrap();

        // Non-vacuous precondition: the restore publishes a populated
        // output (the Shape-B defect was the all-`None` default), so a
        // regression fails here legibly even before the guard's presence
        // rules fire.
        assert!(
            restored.core_output().state.operating_mode.is_some(),
            "the restored output must publish an operating mode"
        );
        assert!(
            restored.core_output().flows.thermal_output_w.is_some(),
            "the restored output must publish its thermal flow"
        );
        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("an indirect-tank checkpoint must restore a contract-valid output");
    }

    /// Port accumulators for the config's declared ports: the indirect
    /// tank declares a thermal port on its zone (2) and a fluid port on
    /// its boiler loop (3) — a bare `PortSlots::default()` fails the step
    /// with "undeclared thermal zone".
    fn ports() -> PortSlots {
        PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(hares_types::ZoneId(2))],
            fluid: vec![
                hares_types::FluidAccumulator::new(
                    hares_types::LoopId(3),
                    hares_types::FluidType::Water,
                ),
                // The DHW draw's outbound loop accumulator.
                hares_types::FluidAccumulator::new(
                    crate::water_heater::DHW_DEMAND_LOOP,
                    hares_types::FluidType::Water,
                ),
            ],
            ..Default::default()
        }
    }

    /// The wet appliances' draw reaches the tank through the wired schedule
    /// column: at every time step the tank's reported draw is the column's
    /// value for that step (the fixture draw is zero here), so a step never
    /// sees a stale or dropped appliance draw.
    #[test]
    fn appliance_draw_column_reaches_the_tank_at_every_step() {
        use hares_types::{
            BoundaryPolicy, DomainUpdate, SCHEDULE_DOMAIN_ID, ScheduleSourceConfig,
            telemetry_keys as tk,
        };

        let mut typed = config().typed::<IndirectTankConfig>().unwrap();
        typed.appliance_draw_flow_rate_source = Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 1,
            boundary: BoundaryPolicy::Clamp,
        });
        let cfg = crate::EquipmentConfig::from_typed(
            "indirect".to_string(),
            "Indirect Tank".to_string(),
            typed,
        )
        .expect("typed config");

        let mut eq = IndirectTank::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        // Per-step appliance draw values [kg/s]: distinct across the steps
        // so a stale read cannot pass.
        let step_draws = [0.0, 0.002, 0.0, 0.005, 0.001];
        for (step, draw_kg_s) in step_draws.iter().enumerate() {
            let mut env = env();
            env.domains.schedule.set_from(&DomainUpdate {
                domain_id: SCHEDULE_DOMAIN_ID,
                zone_temperatures_c: Vec::new(),
                custom_payload: Some(vec![0.0, *draw_kg_s]),
                interzone_exchanges: Vec::new(),
            });
            env.current_time = chrono::FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, step as u32, 0)
                .single()
                .expect("valid");

            let mut p = ports();
            eq.step(&env, Duration::from_secs(60), &mut p).unwrap();

            let got = eq
                .telemetry()
                .get(tk::DRAW_FLOW_RATE_KG_S)
                .unwrap_or_else(|| panic!("step {step}: the tank publishes its draw"));
            assert!(
                (got - draw_kg_s).abs() < 1e-9,
                "step {step}: the tank's draw must be the column's {draw_kg_s} kg/s, got {got}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use hares_types::{EnvironmentState, ZoneId};

    use super::IndirectTank;
    use crate::{Equipment, EquipmentConfig};
    use hares_types::AmbientLocation;

    fn env(zone_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![hares_types::ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: hares_types::WeatherState {
                outdoor_temp_c: 10.0,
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

    fn ambient_test_config(zone_type: &str) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "IT Ambient".to_string(),
            "Indirect Tank".to_string(),
            crate::IndirectTankConfig {
                equipment_id: None,
                zone_id: None,
                boiler_loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                ua_w_per_k: None,
                hx_ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: None,
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                draw_flow_rate_kg_s: Some(0.0),
                avg_water_draw_l_per_day: None,
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: Some(zone_type.to_string()),
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                boiler_loop_flow_rate_kg_s: None,
            },
        )
        .unwrap()
    }

    fn ambient_test_env(conditioned_temp_c: f64, outdoor_temp_c: f64) -> EnvironmentState {
        let mut e = env(21.0);
        e.zones[0].temperature_c = conditioned_temp_c;
        e.weather.outdoor_temp_c = outdoor_temp_c;
        e.ambient_other_space_c = super::super::siting::test_ambient_air();
        e
    }

    /// The configured jacket reaches the indirect tank as the
    /// OpenStudio-HPXML side-wall conductance, and the per-node conductances
    /// sum back to the resolved `ua_w_k`.
    #[test]
    fn jacket_r_value_reaches_the_tank_as_openstudio_side_wall_ua() {
        let ua_base = 4.0_f64;
        let volume_m3 = 0.2_f64;
        let height_m = 1.0_f64;
        let jacket_r_m2_k_w = hares_physics::units::r_value_ip_to_si(10.0);

        let build = |jacket: Option<f64>| {
            let cfg = EquipmentConfig::from_typed(
                "IT Jacket".to_string(),
                "Indirect Tank".to_string(),
                crate::IndirectTankConfig {
                    equipment_id: None,
                    zone_id: Some(1),
                    boiler_loop_id: Some(1),
                    tank_volume_m3: Some(volume_m3),
                    tank_height_m: Some(height_m),
                    ua_w_per_k: Some(ua_base),
                    hx_ua_w_per_k: None,
                    setpoint_c: Some(52.0),
                    deadband_c: Some(2.0),
                    max_tank_temp_c: None,
                    initial_tank_temp_c: Some(40.0),
                    tank_nodes: None,
                    draw_flow_rate_kg_s: Some(0.0),
                    avg_water_draw_l_per_day: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    performance_adjustment: None,
                    zone_type: Some("conditioned".to_string()),
                    first_hour_rating_m3: None,
                    jacket_r_value_m2_k_w: jacket,
                    fixture_delivery_temp_c: None,
                    hot_draw_temp_c: None,
                    boiler_loop_flow_rate_kg_s: None,
                },
            )
            .expect("typed config");
            let mut eq = IndirectTank::new(cfg.clone());
            eq.init(&cfg, &env(21.0)).expect("init should succeed");
            eq
        };
        let resolved_ua = |eq: &IndirectTank| {
            eq.resolved_parameters()
                .iter()
                .find(|p| p.name == "ua_w_k")
                .expect("the indirect tank reports ua_w_k")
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
            "the indirect tank jacket must match the OpenStudio-HPXML side-wall oracle \
             {expected}, got {ua}"
        );
        let sum: f64 = jacketed.tank.ua_per_node().iter().sum();
        assert!(
            (sum - ua).abs() <= 1e-12 * ua.abs().max(1.0),
            "the per-node UAs must sum to the resolved ua_w_k: sum={sum}, ua_w_k={ua}"
        );
    }

    /// An indirect tank in an HPXML location with no modeled zone runs
    /// against the "other non-freezing space" ambient series instead of a
    /// zone id; the read proves which precomputed source the equipment uses.
    #[test]
    fn indirect_tank_ambient_source_for_other_non_freezing_space_location() {
        let cfg = ambient_test_config("other non-freezing space");
        let mut eq = IndirectTank::new(cfg.clone());
        let e = ambient_test_env(22.0, 2.0);
        eq.init(&cfg, &e).unwrap();
        assert_eq!(
            eq.ambient_location(),
            Some(AmbientLocation::OtherNonFreezingSpace),
            "init must resolve the classified ambient placement"
        );
        assert_eq!(eq.descriptor().zone, None);
        assert!((eq.siting.dry_bulb_c(&e, "IT Ambient").unwrap() - 4.44).abs() < 1e-9);
    }

    /// The standing loss of an indirect tank in a location with no modeled
    /// zone leaves through that location's ambient, never into a zone.
    #[test]
    fn ambient_placed_indirect_tank_contributes_nothing_to_any_zone() {
        let cfg = ambient_test_config("other non-freezing space");
        let mut eq = IndirectTank::new(cfg.clone());
        let e = ambient_test_env(22.0, 2.0);
        eq.init(&cfg, &e).unwrap();
        let mut p = hares_types::PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            fluid: eq
                .ports()
                .iter()
                .filter_map(|port| Some((port.loop_id?, port.fluid_type?)))
                .map(|(loop_id, fluid)| hares_types::FluidAccumulator::new(loop_id, fluid))
                .collect(),
            ..Default::default()
        };
        for _ in 0..10 {
            eq.step(&e, std::time::Duration::from_secs(60), &mut p)
                .unwrap();
        }
        for zone in &p.thermal {
            assert_eq!(
                (
                    zone.sensible_gain_w,
                    zone.radiant_gain_w,
                    zone.latent_gain_w
                ),
                (0.0, 0.0, 0.0),
                "an ambient-placed indirect tank must not add heat to {:?}",
                zone.zone
            );
        }
        assert!(
            eq.ports()
                .iter()
                .all(|port| port.port_type != hares_types::PortType::Thermal),
            "an ambient-placed tank declares no thermal port"
        );
    }

    #[test]
    fn indirect_tank_errors_on_unresolved_zone_and_unclassified_location() {
        let cfg = ambient_test_config("in between somewhere");
        let mut eq = IndirectTank::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(21.0))
            .expect_err("an unclassifiable location with no zone must fail init");
        let message = err.to_string();
        assert!(
            message.contains("IT Ambient"),
            "the error must name the water heater, got: {message}"
        );
        assert!(
            message.contains("in between somewhere"),
            "the error must name the unresolved zone_type, got: {message}"
        );
    }
}
