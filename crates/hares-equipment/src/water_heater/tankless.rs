//! Tankless (on-demand) water heater model.

use chrono::Timelike;
use std::borrow::Cow;
use std::time::Duration;

use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FluidType, FuelPower, FuelType, HaresError,
    OperatingMode, PortContribution, PortDeclaration, PortSlots, ScheduleSource,
    ScheduleSourceState, Telemetry, TelemetryField, TelemetrySlotCache, UsageGroup,
    demand_response_command, telemetry_keys as tk, validate_usage_multiplier,
};
use serde::{Deserialize, Serialize};

use hares_physics::constants::{CP_LIQUID_WATER_J_KG_K, GALLONS_PER_MINUTE_TO_KG_PER_SECOND};
use hares_physics::water_density_kg_m3;

use crate::schedule_helpers::{capture_schedule_source_state, restore_optional_source};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

use super::siting::Siting;
use super::step_setpoint_c;
use super::tank_thermostat_update;
use super::wh_config::TanklessWaterHeaterConfig;
use super::{DEFAULT_FIXTURE_DELIVERY_TEMP_C, DEFAULT_SETPOINT_C, tmv_hot_fraction};
use crate::config::{constructor_equipment_id, equipment_id_from_config};

const DEFAULT_EF: f64 = 0.9;
/// Default rated thermal capacity (W). OCHRE uses 20 kW for tankless.
const DEFAULT_MAX_THERMAL_POWER_W: f64 = 20_000.0;
const TANKLESS_WH_CHECKPOINT_VERSION: u32 = 4;
#[derive(Clone, Debug, Serialize, Deserialize)]
struct TanklessState {
    setpoint_c: f64,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    outlet_temp_c: f64,
    thermal_output_w: f64,
    fuel_input_w: f64,
    parasitic_electric_w: f64,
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

pub struct TanklessWH {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    fuel_type: FuelType,
    setpoint_c: f64,
    /// The configured setpoint, which the release form restores.
    configured_setpoint_c: f64,
    efficiency_factor: f64,
    // si-guard-ignore: `GPM` in doc comment reflects HPXML user-facing config field unit; the
    // value is converted to kg/s (SI) at init and never used imperially in simulation.
    /// Minimum flow rate [kg/s] required for the burner to engage.
    /// Typical tankless flow sensors require ~0.03 kg/s (≈0.5 GPM).
    /// Defaults to 0.0 (no minimum) for backward compatibility.
    min_flow_kg_s: f64,
    /// Immutable rated maximum thermal output (W). Never mutated by control signals.
    /// Mirrors OCHRE's `capacity_rated`.
    rated_thermal_power_w: f64,
    /// Transient power limit from PowerLimit control signal (W thermal).
    /// Applied per-step as `min(rated, limit)`. Reset to `None` each step.
    power_limit_w: Option<f64>,
    /// Continuous electric standby draw for a combustion unit's ignition
    /// controller (W). Applies when `fuel_type` is not electric; always
    /// present regardless of burner state.
    parasitic_power_w: f64,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    inlet_temp_c: f64,
    /// TMV fixture delivery temperature [°C] the fixture draw is tempered to.
    /// Appliance draws stay untempered. Defaults to 40.6 C.
    fixture_delivery_temp_c: f64,
    draw_flow_rate_kg_s: f64,
    draw_flow_rate_kg_s_source: Option<ScheduleSource>,
    mains_temp_c_source: Option<ScheduleSource>,
    /// The wet appliances' untempered draw [kg/s], from its schedule column.
    appliance_draw_source: Option<ScheduleSource>,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// control electronics at unity power factor by class default (Q exactly
    /// zero; the row is constant power by declaration, so the draw's
    /// deep-sag multiplier is exactly 1 at every voltage).
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    // --- Demand response state ---
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    dr_level: DRLevel,
    // Transient load fraction from LoadFraction control signal; reset each step.
    ctrl_load_fraction: f64,
    /// Latched runtime DHW usage multiplier (default 1.0).
    runtime_usage_multiplier: f64,
    /// The zone or no-zone location the unit sits in, resolved at init.
    siting: Siting,
    /// Tracks hourly/daily draw volumes for observer capture and invariant checks.
    draw_tracker: super::DrawVolumeTracker,
    telemetry_caches: TanklessWhTelemetryCaches,
}

/// Slot caches for the tankless water heater's per-step telemetry writes, so
/// a steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct TanklessWhTelemetryCaches {
    outlet_temp_c: TelemetrySlotCache,
    thermal_output_w: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    parasitic_electric_w: TelemetrySlotCache,
    draw_flow_rate_kg_s: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
}

impl TanklessWH {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let siting = Siting::from_constructor_config(&config);
        // Construction is infallible: a malformed payload gets placeholder
        // metadata here and is rejected with its full context by init.
        let (fuel_type, zone_type) = config
            .typed::<TanklessWaterHeaterConfig>()
            .map_or((FuelType::Gas, None), |typed| {
                (typed.fuel_type, typed.zone_type)
            });

        let ports = build_ports(fuel_type);

        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::WATER_HEATING,
                equipment_type: Cow::Borrowed("Tankless Water Heater"),
                zone: siting.zone(),
                fuel: fuel_type,
                stage: ExecutionStage::Thermal,
                control_capabilities: ControlCapabilities::THERMAL_SETPOINT
                    | ControlCapabilities::DUTY_CYCLE
                    | ControlCapabilities::MODE_OVERRIDE
                    | ControlCapabilities::LOAD_FRACTION
                    | ControlCapabilities::POWER_LIMIT
                    | ControlCapabilities::DEMAND_RESPONSE
                    | ControlCapabilities::USAGE_MULTIPLIER,
                core_capabilities: core_capabilities_for_fuel(fuel_type),
                telemetry_fields: telemetry_fields(),
                zone_type,
            },
            ports,
            telemetry: default_telemetry(),
            core_output: CoreOutput::default(),
            fuel_type,
            setpoint_c: DEFAULT_SETPOINT_C,
            configured_setpoint_c: DEFAULT_SETPOINT_C,
            efficiency_factor: DEFAULT_EF,
            min_flow_kg_s: 0.0,
            rated_thermal_power_w: DEFAULT_MAX_THERMAL_POWER_W,
            power_limit_w: None,
            parasitic_power_w: 0.0,
            duty_cycle: 1.0,
            mode_override: None,
            inlet_temp_c: 10.0,
            fixture_delivery_temp_c: DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            draw_flow_rate_kg_s: 0.0,
            draw_flow_rate_kg_s_source: None,
            mains_temp_c_source: None,
            appliance_draw_source: None,
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            dr_setpoint_offset_c: 0.0,
            dr_load_fraction: 1.0,
            dr_duration_remaining_s: None,
            dr_level: DRLevel::Normal,
            ctrl_load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            siting,
            draw_tracker: super::DrawVolumeTracker::new(),
            telemetry_caches: TanklessWhTelemetryCaches::default(),
        }
    }

    fn effective_setpoint_c(&self, env: &EnvironmentState) -> f64 {
        // The freeze protection: a period zeroing the water_heater row
        // holds the delivery setpoint at 2 C for the step.
        step_setpoint_c(env, self.setpoint_c + self.dr_setpoint_offset_c)
    }

    fn is_enabled(&self) -> bool {
        !matches!(self.mode_override, Some(OperatingMode::Off))
            && self.duty_cycle > 0.0
            && self.dr_load_fraction > 0.0
    }
}

impl TanklessWH {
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

impl TanklessWH {
    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        let c = config.require_typed::<TanklessWaterHeaterConfig>("Tankless Water Heater")?;
        c.validate()?;

        // Preserve-when-absent: an absent `equipment_id` key keeps the
        // descriptor's existing (assembly-injected) identity instead of
        // clobbering it — `None` from the tri-state reader means "not
        // configured here", not "unassigned".
        if let Some(id) = equipment_id_from_config(config)? {
            self.descriptor.id = EquipmentId(id);
        }
        // A tankless unit stores no water, so it has no standing loss and
        // reads no ambient air; its placement still must resolve.
        self.siting.resolve(config, c.zone_type.as_deref())?;
        self.descriptor.zone = self.siting.zone();
        self.fuel_type = c.fuel_type;
        self.descriptor.fuel = self.fuel_type;
        self.descriptor.core_capabilities = core_capabilities_for_fuel(self.fuel_type);
        self.ports = build_ports(self.fuel_type);

        self.setpoint_c = c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C);
        self.configured_setpoint_c = self.setpoint_c;
        self.fixture_delivery_temp_c = c
            .fixture_delivery_temp_c
            .unwrap_or(DEFAULT_FIXTURE_DELIVERY_TEMP_C);

        // Fallback chain for efficiency factor:
        // 1. energy_factor — pre-2015 EF test procedure value (direct use).
        // 2. uniform_energy_factor - post-2015 UEF test procedure value,
        //    taken as the energy factor directly: OCHRE's
        //    instantaneous-water-heater branch (hpxml.py:1055-1058) reads
        //    `energy_factor = uniform_energy_factor` with no conversion -
        //    the RESNET storage-tank conversion (`EF = 0.9066·UEF +
        //    0.0711`, which the gas storage heater here applies) is the
        //    storage branch's alone, and the RESNET calculator defines a
        //    separate instantaneous form OCHRE does not use.
        // 3. DEFAULT_EF — 0.9, a plausible tankless WH efficiency.
        let raw_ef = if let Some(ef) = c.energy_factor {
            ef
        } else if let Some(uef) = c.uniform_energy_factor {
            uef
        } else {
            DEFAULT_EF
        };
        self.efficiency_factor = if let Some(perf_adj) = c.performance_adjustment {
            (raw_ef * perf_adj.clamp(0.0, 1.0)).max(1e-6)
        } else {
            raw_ef.max(1e-6)
        };

        /* si-guard-ignore: `gpm` in field name `min_flow_gpm` is an HPXML-convention
        config field; the value is immediately converted to kg/s (SI). */
        self.min_flow_kg_s = c
            .min_flow_kg_s
            .or_else(|| {
                c.min_flow_gpm
                    .map(|v| v * GALLONS_PER_MINUTE_TO_KG_PER_SECOND)
            }) // si-guard-ignore: `gpm` field name is HPXML convention; converted to kg/s
            .unwrap_or(0.0)
            .max(0.0);

        #[cfg(debug_assertions)]
        assert!(
            (0.0..=1.0).contains(&self.efficiency_factor),
            "efficiency_factor must be in [0.0, 1.0], got {}",
            self.efficiency_factor
        );
        self.rated_thermal_power_w = c
            .heating_capacity_w
            .unwrap_or(DEFAULT_MAX_THERMAL_POWER_W)
            .max(0.0);
        self.power_limit_w = None;
        self.parasitic_power_w = c.parasitic_power_w.unwrap_or(0.0).max(0.0);
        self.duty_cycle = 1.0;
        self.mode_override = None;
        self.inlet_temp_c = if let Some(inlet_temp_c) = c.inlet_temp_c {
            inlet_temp_c
        } else if let Some(source_cfg) = c.mains_temp_c_source.clone() {
            // A configured source's read failure is corrupt input, not the
            // absence of a source: the error names the heater, the same
            // contract the storage heaters' step reads follow.
            let mut source = source_cfg.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:mains_temp_c_source", config.name),
            );
            source.value_at(env).map_err(|err| {
                HaresError::Equipment(format!("Tankless Water Heater '{}': {err}", config.name))
            })?
        } else {
            super::require_mains_temp_c(env, "Tankless Water Heater")?
        };
        self.draw_flow_rate_kg_s = c.draw_flow_rate_kg_s.unwrap_or(0.0);
        self.draw_flow_rate_kg_s_source = c.draw_flow_rate_source.map(|source| {
            source.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:draw_flow_rate_source", config.name),
            )
        });
        self.mains_temp_c_source = c.mains_temp_c_source.map(|source| {
            source.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:mains_temp_c_source", config.name),
            )
        });
        self.appliance_draw_source = c.appliance_draw_flow_rate_source.map(|source| {
            source.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:appliance_draw_flow_rate_source", config.name),
            )
        });
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);

        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.ctrl_load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.telemetry = default_telemetry();
        self.core_output = CoreOutput::default();
        self.draw_tracker = super::DrawVolumeTracker::new();
        Ok(())
    }
}

impl Equipment for TanklessWH {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            self.draw_flow_rate_kg_s_source.as_ref(),
            self.mains_temp_c_source.as_ref(),
            self.appliance_draw_source.as_ref(),
        ])
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        let mut sources = [
            self.draw_flow_rate_kg_s_source.as_mut(),
            self.mains_temp_c_source.as_mut(),
            self.appliance_draw_source.as_mut(),
        ];
        Ok(crate::schedule_helpers::remap_schedule_sources(
            &mut sources,
            remaps,
        ))
    }

    fn checkpoint_version() -> u32 {
        TANKLESS_WH_CHECKPOINT_VERSION
    }

    fn usage_group(&self) -> Option<UsageGroup> {
        Some(UsageGroup::WaterHeaters)
    }

    fn reset_stochastic_state(&mut self) {
        // The draw, mains and appliance sources at their seeds and
        // cursors: the production phase reads them from the construction
        // position, whatever the warm-up drew.
        if let Some(source) = self.draw_flow_rate_kg_s_source.as_mut() {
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
                "heating_capacity_w",
                self.rated_thermal_power_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "setpoint_c",
                self.setpoint_c,
                hares_types::Unit::Celsius,
            ),
        ]
    }

    fn water_heater_schedule_info(&self) -> Option<hares_types::WaterHeaterScheduleInfo> {
        Some(hares_types::WaterHeaterScheduleInfo {
            class: "Tankless Water Heater".to_string(),
            instance_name: self.descriptor.name.clone(),
            hot_supply_temp_c: self.configured_setpoint_c,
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

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.init_typed(config, env)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        // Grid outage (de-energized bus): an electric tankless heater has no supply
        // power and cannot fire — cold water passes through unheated. Gating
        // here (the root of dispatch) keeps the energy balance consistent:
        // previously only the *reported* electric draw was zeroed while the
        // water was still heated to setpoint. Gas-fired units keep firing
        // (fuel-side heat is unaffected); their electric ignition-controller
        // parasitic is zeroed separately in `step`.
        if self.fuel_type == FuelType::Electric && !env.grid.bus_energized(self.electrical_bus_id())
        {
            return OperatingMode::Off;
        }

        if self.is_enabled() {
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
        let mode = self.update_control(env);

        let duty =
            (self.duty_cycle * self.dr_load_fraction * self.ctrl_load_fraction).clamp(0.0, 1.0);
        // DR may offset setpoint; use effective setpoint for thermal calculation.
        let setpoint_c = self.effective_setpoint_c(env);
        let draw_flow_rate_kg_s_source = self.draw_flow_rate_kg_s_source.as_mut();
        let mains_temp_c_source = self.mains_temp_c_source.as_mut();
        let (inlet_temp_c, schedule_draw_kg_s) = super::resolve_storage_step_inputs(
            env,
            &self.descriptor.name,
            self.inlet_temp_c,
            self.draw_flow_rate_kg_s,
            draw_flow_rate_kg_s_source,
            mains_temp_c_source,
        )?;
        let delta_t_c = (setpoint_c - inlet_temp_c).max(0.0);

        // Effective capacity: rated power, optionally clamped by PowerLimit signal.
        let effective_max_w = match self.power_limit_w {
            Some(limit) => self.rated_thermal_power_w.min(limit),
            None => self.rated_thermal_power_w,
        };

        // The wet appliances' untempered draw rides its own schedule column
        // beside the tempered fixture draw.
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
            schedule_draw_kg_s,
            appliance_draw_kg_s,
            self.runtime_usage_multiplier,
        )?;
        let total_draw_kg_s = draws.total_kg_s;

        // Only the fixture draw is tempered: its hot fraction passes through
        // the heat exchanger, the rest is cold mains blended at the fixture.
        // Appliance draws take hot water directly and stay untempered.
        let fixture_hot_kg_s = draws.fixture_kg_s
            * tmv_hot_fraction(self.fixture_delivery_temp_c, setpoint_c, inlet_temp_c);
        let nominal_hot_draw_kg_s = fixture_hot_kg_s + draws.appliance_kg_s;
        // Instantaneous thermal demand of the hot-side flow to reach setpoint,
        // before the duty-cycle time averaging. Validate it before the
        // draw tracker or any port sees the scaled draws.
        let demand_inst_w = nominal_hot_draw_kg_s * CP_LIQUID_WATER_J_KG_K * delta_t_c;
        if !fixture_hot_kg_s.is_finite()
            || !nominal_hot_draw_kg_s.is_finite()
            || !demand_inst_w.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "{}: tankless hot-side demand is non-finite: hot draw {nominal_hot_draw_kg_s} kg/s, demand {demand_inst_w} W",
                self.descriptor.name
            )));
        }
        let draw_volume_l = super::dhw_draw_volume_l(
            &self.descriptor.name,
            total_draw_kg_s,
            water_density_kg_m3(inlet_temp_c),
            dt,
        )?;
        self.draw_tracker.validate_accumulation(
            &self.descriptor.name,
            draw_volume_l,
            env.civil_time().hour(),
        )?;

        // The heat exchanger can only fire on real hot-side flow; every
        // non-firing branch adds no heat and passes water through at inlet.
        let can_heat = mode == OperatingMode::Heating
            && nominal_hot_draw_kg_s > self.min_flow_kg_s
            && delta_t_c > 0.0
            && duty > 0.0
            && effective_max_w > 0.0;

        let (thermal_output_w, outlet_temp_c) = if can_heat {
            if demand_inst_w <= effective_max_w {
                // Within capacity: deliver setpoint temperature.
                (demand_inst_w * duty, setpoint_c)
            } else {
                // Over-capacity: the burner fires at `effective_max_w` during
                // its on-fraction, and the outlet temperature solves the
                // coupled TMV and heat-exchanger equilibrium at that power.
                let outlet_c = over_capacity_outlet_temp_c(
                    inlet_temp_c,
                    setpoint_c,
                    self.fixture_delivery_temp_c,
                    draws.fixture_kg_s,
                    draws.appliance_kg_s,
                    effective_max_w,
                );
                (effective_max_w * duty, outlet_c)
            }
        } else {
            // Non-firing (Off, hot flow at or below minimum, setpoint at or
            // below inlet, zero duty, or zero capacity): zero heat added,
            // water passes through at inlet temperature.
            (0.0, inlet_temp_c)
        };

        let fuel_input_w = thermal_output_w / self.efficiency_factor;
        if !fuel_input_w.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{}: tankless fuel input is non-finite: thermal output {thermal_output_w} W \
                 at efficiency {}",
                self.descriptor.name, self.efficiency_factor
            )));
        }
        self.draw_tracker.accumulate(
            &self.descriptor.name,
            draw_volume_l,
            env.civil_time().hour(),
        )?;

        let mut fuel_w_for_core = None;
        let mut parasitic_electric_w_reported = 0.0_f64;
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the electric element and the gas unit's
        // ignition parasitic run for the energized fraction. The gas-side
        // heat is not electric-dependent and is unaffected.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let full_fuel_input_w = fuel_input_w;
        let (thermal_output_w, fuel_input_w) = if self.fuel_type == FuelType::Electric {
            (
                availability.served(thermal_output_w),
                availability.served(fuel_input_w),
            )
        } else {
            (thermal_output_w, fuel_input_w)
        };
        let switchover_unserved_w;
        let (electric_w_for_core, reactive_var_for_core) = if self.fuel_type == FuelType::Electric {
            // Grid outage is gated at the root in `update_control` (electric
            // units are forced Off on a de-energized bus, making fuel_input_w zero),
            // so delivered heat and metered draw are always consistent here.
            // The declared deep-sag response: the draw evaluates the unit
            // row at the ACTUAL bus voltage (the tankless class's row is
            // constant power by declaration, so the multiplier is exactly 1
            // at every voltage: the uniform evaluation keeps the contract
            // total across the fleet). Q from the already-computed real
            // power.
            let electric_w = full_fuel_input_w
                * self
                    .zip
                    .deep_sag_real_multiplier(env.grid.bus_voltage_pu(self.electrical_bus_id()));
            let reactive_var = self.zip.reactive_var_cached(
                &self.zip_pf_cache,
                electric_w,
                env.grid.bus_voltage_pu(self.electrical_bus_id()),
            );
            switchover_unserved_w = availability.unserved(electric_w);
            let electric_w = availability.served(electric_w);
            let reactive_var = availability.served(reactive_var);
            if electric_w > 0.0 || reactive_var != 0.0 {
                ports.accumulate(&PortContribution::Electrical {
                    active_power_w: electric_w,
                    reactive_power_var: reactive_var,
                    bus_id: self.electrical_bus_id(),
                    switchover_unserved_w,
                })?;
            }
            ((electric_w).max(0.0), reactive_var)
        } else {
            if fuel_input_w > 0.0 {
                ports.accumulate(&PortContribution::Fuel {
                    fuel_type: self.fuel_type,
                    consumption_w: fuel_input_w,
                })?;
            }
            fuel_w_for_core = Some(FuelPower {
                fuel_type: self.fuel_type,
                consumption_w: fuel_input_w.max(0.0),
            });
            // A combustion unit's ignition controller draws electricity
            // continuously regardless of burner state: the OCHRE
            // bedroom-indexed standby parasitic (ochre/utils/hpxml.py:1188-1190)
            // or a configured override.
            // Grid outage guard and Rule R1 Q as above.
            let parasitic_w = if !env.grid.bus_energized(self.electrical_bus_id()) {
                0.0
            } else {
                self.parasitic_power_w
            };
            let parasitic_var = self.zip.reactive_var_cached(
                &self.zip_pf_cache,
                parasitic_w,
                env.grid.bus_voltage_pu(self.electrical_bus_id()),
            );
            switchover_unserved_w = availability.unserved(parasitic_w);
            let parasitic_w = availability.served(parasitic_w);
            let parasitic_var = availability.served(parasitic_var);
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: parasitic_w,
                reactive_power_var: parasitic_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
            parasitic_electric_w_reported = parasitic_w.max(0.0);
            ((parasitic_w).max(0.0), parasitic_var)
        };

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.outlet_temp_c,
            tk::OUTLET_TEMP_C,
            outlet_temp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.thermal_output_w,
            tk::THERMAL_OUTPUT_W,
            thermal_output_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            fuel_input_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.parasitic_electric_w,
            tk::PARASITIC_ELECTRIC_W,
            parasitic_electric_w_reported,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_var_for_core,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.draw_flow_rate_kg_s,
            tk::DRAW_FLOW_RATE_KG_S,
            total_draw_kg_s,
        );
        let has_nonzero_flow = electric_w_for_core > 0.0 || fuel_input_w > 0.0;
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
        let core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_w_for_core)),
                reactive_power_var: Some(reactive_var_for_core),
                fuel_w: fuel_w_for_core,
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

        // Reset transient signals after this step so they do not carry over
        // unless reapplied by the controller.
        self.ctrl_load_fraction = 1.0;
        self.power_limit_w = None;
        self.core_output = core_output;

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

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &TanklessState {
                setpoint_c: self.setpoint_c,
                duty_cycle: self.duty_cycle,
                mode_override: self.mode_override,
                outlet_temp_c: self.telemetry.get(tk::OUTLET_TEMP_C).unwrap_or(0.0),
                thermal_output_w: self.telemetry.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
                fuel_input_w: self.telemetry.get(tk::FUEL_INPUT_W).unwrap_or(0.0),
                parasitic_electric_w: self.telemetry.get(tk::PARASITIC_ELECTRIC_W).unwrap_or(0.0),
                reactive_power_var: self.telemetry.get(tk::REACTIVE_POWER_KVAR).unwrap_or(0.0),
                draw_flow_rate_kg_s: self.telemetry.get(tk::DRAW_FLOW_RATE_KG_S).unwrap_or(0.0),
                dr_level: self.dr_level,
                dr_setpoint_offset_c: self.dr_setpoint_offset_c,
                dr_load_fraction: self.dr_load_fraction,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                draw_source_state: self
                    .draw_flow_rate_kg_s_source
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
            "TanklessWH",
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
        crate::serial::rollback_core_snapshot(state, "TanklessWH", self.descriptor().id, |snap| {
            snap.extra_none("TanklessWH", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: TanklessState = load_versioned(
            state,
            Self::checkpoint_version(),
            "TanklessWH",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier = super::restore_runtime_usage_multiplier(
            "TanklessWH",
            decoded.runtime_usage_multiplier,
        )?;
        self.setpoint_c = decoded.setpoint_c;
        self.duty_cycle = decoded.duty_cycle;
        self.mode_override = decoded.mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_setpoint_offset_c = decoded.dr_setpoint_offset_c;
        self.dr_load_fraction = decoded.dr_load_fraction;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        restore_optional_source(
            &mut self.draw_flow_rate_kg_s_source,
            decoded.draw_source_state,
        )?;
        restore_optional_source(&mut self.mains_temp_c_source, decoded.mains_source_state)?;
        restore_optional_source(
            &mut self.appliance_draw_source,
            decoded.appliance_draw_source_state,
        )?;
        self.runtime_usage_multiplier = runtime_usage_multiplier;
        self.ctrl_load_fraction = 1.0;
        self.power_limit_w = None;

        self.telemetry
            .insert(tk::OUTLET_TEMP_C, decoded.outlet_temp_c);
        self.telemetry
            .insert(tk::THERMAL_OUTPUT_W, decoded.thermal_output_w);
        self.telemetry
            .insert(tk::FUEL_INPUT_W, decoded.fuel_input_w);
        self.telemetry
            .insert(tk::PARASITIC_ELECTRIC_W, decoded.parasitic_electric_w);
        self.telemetry
            .insert(tk::REACTIVE_POWER_KVAR, decoded.reactive_power_var);
        self.telemetry
            .insert(tk::DRAW_FLOW_RATE_KG_S, decoded.draw_flow_rate_kg_s);
        self.telemetry.insert(
            tk::OPERATING_MODE,
            if decoded.thermal_output_w > 0.0 {
                1.0
            } else {
                0.0
            },
        );
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal: the flows from the
        // checkpointed `fuel_input_w`/`parasitic_electric_w`/
        // `reactive_power_var` (the fuel-vs-electric arm the step itself
        // selects on `fuel_type`), the mode re-derived by the step's own
        // rule (`Heating.resolve_idle` on the restored nonzero flow).
        // `CoreOutput::default()` (all fields `None`) violates the
        // capability-presence rules for every declared capability — the
        // restore contract is that a checkpoint restores a state
        // `validate_core_contract` accepts.
        let electric_w_for_core = if self.fuel_type == FuelType::Electric {
            (decoded.fuel_input_w).max(0.0)
        } else {
            (decoded.parasitic_electric_w).max(0.0)
        };
        let fuel_w_for_core = (self.fuel_type != FuelType::Electric).then_some(FuelPower {
            fuel_type: self.fuel_type,
            consumption_w: decoded.fuel_input_w.max(0.0),
        });
        let has_nonzero_flow = electric_w_for_core > 0.0 || decoded.fuel_input_w > 0.0;
        let restored_mode = OperatingMode::Heating.resolve_idle(has_nonzero_flow, None);
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_w_for_core)),
                reactive_power_var: Some(decoded.reactive_power_var),
                fuel_w: fuel_w_for_core,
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
                if let Some(band_c) = update.band_c {
                    return Err(HaresError::Control(format!(
                        "a tankless water heater has no thermostat switching band, got \
                         deadband_c {band_c}"
                    )));
                }
                self.setpoint_c = update.setpoint_c(self.setpoint_c, self.configured_setpoint_c);
            }
            ControlSignal::DutyCycle { on_fraction, .. } => {
                if !on_fraction.is_finite() || !(0.0..=1.0).contains(on_fraction) {
                    return Err(HaresError::Control(format!(
                        "invalid duty cycle for TanklessWH: {on_fraction}"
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
                // For gas units, max_power_w caps fuel consumption; thermal limit
                // = fuel_limit × efficiency. For electric units, it directly caps
                // electrical input which equals thermal output / efficiency.
                let limit_w = ((max_power_w) * self.efficiency_factor).max(0.0);
                self.power_limit_w = Some(limit_w);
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
        "Tankless Water Heater",
        Box::new(|config| Box::new(TanklessWH::new(config))),
    );
    registry.register(
        "Gas Tankless Water Heater",
        Box::new(|config| Box::new(TanklessWH::new(config))),
    );
}

/// Build port declarations for a tankless water heater.
///
/// Electric: one Electrical port only.
/// Combustion: one Fuel port + one Electrical port (for the ignition controller parasitic).
fn build_ports(fuel_type: FuelType) -> Vec<PortDeclaration> {
    let dhw_port = PortDeclaration::fluid(super::DHW_DEMAND_LOOP, FluidType::Water);
    if fuel_type == FuelType::Electric {
        vec![PortDeclaration::electrical(), dhw_port]
    } else {
        vec![
            PortDeclaration::fuel(),
            PortDeclaration::electrical(),
            dhw_port,
        ]
    }
}

fn core_capabilities_for_fuel(fuel_type: FuelType) -> CoreCapabilities {
    let mut capabilities =
        CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE | CoreCapabilities::HAS_MODE;
    if fuel_type != FuelType::Electric {
        capabilities |= CoreCapabilities::FUEL;
    }
    capabilities
}

/// The heat-exchanger outlet temperature when the instantaneous demand
/// exceeds `effective_max_w`, solving the coupled TMV and heat-exchanger
/// equilibrium in closed form with no iteration.
///
/// The burner delivers exactly `effective_max_w`, so the outlet is the
/// temperature that makes the hot-side flow carry that power. The fixture
/// draw is tempered to `fixture_delivery_temp_c` by the thermostatic mixing
/// valve; the appliance draw leaves the exchanger untempered. With an
/// appliance draw, the solution is continuous at both `q_at_fix_w` (the power
/// at which the valve first needs no cold dilution) and the within-capacity
/// boundary at `setpoint_c`. For a fixture-only draw with
/// `inlet_temp_c < fixture_delivery_temp_c < setpoint_c`, that boundary has no
/// unique outlet: every temperature from the fixture target through the
/// setpoint carries the same fixture heat, and the caller's `<=` branch chooses
/// the setpoint.
fn over_capacity_outlet_temp_c(
    inlet_temp_c: f64,
    setpoint_c: f64,
    fixture_delivery_temp_c: f64,
    fixture_draw_kg_s: f64,
    appliance_draw_kg_s: f64,
    effective_max_w: f64,
) -> f64 {
    let cp = CP_LIQUID_WATER_J_KG_K;
    // Cold mains already satisfies the fixture target: only the untempered
    // appliance draw reaches the exchanger (the caller guarantees it is
    // positive, since the hot-side flow exceeds the firing threshold).
    if fixture_delivery_temp_c <= inlet_temp_c {
        return inlet_temp_c + effective_max_w / (appliance_draw_kg_s * cp);
    }
    if fixture_delivery_temp_c < setpoint_c {
        let dt_fix = fixture_delivery_temp_c - inlet_temp_c;
        let q_fix_w = fixture_draw_kg_s * cp * dt_fix;
        let q_at_fix_w = (fixture_draw_kg_s + appliance_draw_kg_s) * cp * dt_fix;
        if appliance_draw_kg_s > 0.0 && effective_max_w > q_at_fix_w {
            // The valve holds the fixture at its target; the surplus heats
            // the untempered appliance draw above it.
            return inlet_temp_c + (effective_max_w - q_fix_w) / (appliance_draw_kg_s * cp);
        }
    }
    // The valve saturates at full hot, or the target is at or above the
    // setpoint: the whole mixed draw passes through the exchanger.
    inlet_temp_c + effective_max_w / ((fixture_draw_kg_s + appliance_draw_kg_s) * cp)
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(6);
    telemetry.insert(tk::OUTLET_TEMP_C, 0.0);
    telemetry.insert(tk::THERMAL_OUTPUT_W, 0.0);
    telemetry.insert(tk::FUEL_INPUT_W, 0.0);
    telemetry.insert(tk::PARASITIC_ELECTRIC_W, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::DRAW_FLOW_RATE_KG_S, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry
}

fn telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::temp_c(tk::OUTLET_TEMP_C, "Delivered outlet water temperature"),
        TelemetryField::power_w(tk::THERMAL_OUTPUT_W, "Instantaneous thermal output"),
        TelemetryField::power_w(tk::FUEL_INPUT_W, "Input fuel/electric power"),
        TelemetryField::power_w(
            tk::PARASITIC_ELECTRIC_W,
            "Combustion ignition controller standby electric draw (non-electric units)",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::flow_mean(
            tk::DRAW_FLOW_RATE_KG_S,
            hares_types::Unit::KilogramPerSecond,
            "Domestic hot water draw flow rate",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "0=Off, 1=Heating",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        EnvironmentState, FuelType, GridState, PortDeclaration, PortSlots, ScheduleSourceConfig,
        WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use hares_physics::constants::CP_LIQUID_WATER_J_KG_K;

    use super::DEFAULT_EF;
    use super::DEFAULT_SETPOINT_C;
    use super::TanklessWH;
    use crate::water_heater::DHW_DEMAND_LOOP;
    use crate::{Equipment, EquipmentConfig, TanklessWaterHeaterConfig};
    use hares_types::AmbientLocation;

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
                mains_temp_c: 20.0,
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

    fn env_with_mains(mains_c: f64) -> EnvironmentState {
        let mut env = env();
        env.weather.mains_temp_c = mains_c;
        env
    }

    #[test]
    fn thermal_setpoint_band_is_rejected_for_a_heater_without_a_tank_thermostat() {
        use hares_types::ControlSignal;
        let cfg = config();
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        let setpoint_before = eq.setpoint_c;
        for (setpoint, db) in [(None, 1.0), (Some(50.0), 1.0)] {
            eq.apply_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: setpoint,
                cooling_setpoint_c: None,
                deadband_c: Some(db),
            })
            .expect_err("a tankless heater has no switching band to set");
            assert_eq!(eq.setpoint_c, setpoint_before);
        }
        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(50.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        assert_eq!(eq.setpoint_c, 50.0);
    }

    /// Reactive-power contract for tankless water heaters: control
    /// electronics at unity power factor (class default) → Q is exactly
    /// Some(0.0) while drawing power, REACTIVE declared, channels agree.
    #[test]
    fn reactive_power_is_some_zero_at_unity_pf() {
        for fuel in [FuelType::Gas, FuelType::Electric] {
            let mut typed = typed_config();
            typed.fuel_type = fuel;
            if fuel == FuelType::Electric {
                typed.energy_factor = Some(0.95);
            }
            let ochre_class = match fuel {
                FuelType::Electric => "Tankless Water Heater",
                _ => "Gas Tankless Water Heater",
            };
            let config =
                EquipmentConfig::from_typed("Tankless".to_string(), ochre_class.to_string(), typed)
                    .unwrap();
            let mut eq = TanklessWH::new(config.clone());
            let env = env();
            eq.init(&config, &env).unwrap();
            assert!(
                eq.descriptor()
                    .core_capabilities
                    .contains(hares_types::CoreCapabilities::REACTIVE),
                "tankless WH must declare REACTIVE"
            );
            assert_eq!(
                eq.zip.pf, 1.0,
                "class default pf must be unity ({ochre_class})"
            );

            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            assert!(
                ports.electrical.load_power_w > 0.0,
                "{ochre_class}: burner draw or parasitic controller must draw power"
            );
            assert_eq!(ports.electrical.reactive_power_var, 0.0);
            assert_eq!(eq.core_output().flows.reactive_power_var, Some(0.0));
            assert_eq!(eq.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
            hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
                .expect("core contract must hold with REACTIVE declared");
        }
    }

    fn config_from_typed(cfg: TanklessWaterHeaterConfig) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Tankless".to_string(),
            "Tankless Water Heater".to_string(),
            cfg,
        )
        .unwrap()
    }

    /// The UEF a tankless unit declares is its energy factor: OCHRE's
    /// instantaneous-water-heater branch (hpxml.py:1055-1058) reads
    /// `energy_factor = uniform_energy_factor` with no conversion - the
    /// RESNET storage-tank conversion (EF = 0.9066·UEF + 0.0711) is the
    /// storage branch's alone and understated the instantaneous fuel
    /// meter's efficiency by about 2 percent at UEF 0.95.
    #[test]
    fn the_uef_is_the_energy_factor_for_a_tankless_unit() {
        let mut typed = typed_config();
        typed.energy_factor = None;
        typed.uniform_energy_factor = Some(0.95);
        typed.performance_adjustment = None;
        let config = config_from_typed(typed);
        let mut eq = TanklessWH::new(config.clone());
        eq.init(&config, &env()).unwrap();
        assert!(
            (eq.efficiency_factor - 0.95).abs() < 1e-9,
            "a tankless unit's UEF is its EF (the OCHRE instantaneous branch), got {}",
            eq.efficiency_factor
        );
    }

    /// The init's efficiency chain is the EF, then the UEF, then the
    /// 0.9 default: a config declaring both reads the EF (the field
    /// docs' precedence, the shadowed-override reject's subject), and a
    /// config declaring neither reads the default rather than
    /// substituting a spread value for the missing declaration.
    #[test]
    fn the_efficiency_chain_is_ef_then_uef_then_the_default() {
        let mut both = typed_config();
        both.energy_factor = Some(0.8);
        both.uniform_energy_factor = Some(0.95);
        both.performance_adjustment = None;
        let config = config_from_typed(both);
        let mut eq = TanklessWH::new(config.clone());
        eq.init(&config, &env()).unwrap();
        assert!(
            (eq.efficiency_factor - 0.8).abs() < 1e-9,
            "the EF is read ahead of the UEF when both stand, got {}",
            eq.efficiency_factor
        );

        let mut neither = typed_config();
        neither.energy_factor = None;
        neither.uniform_energy_factor = None;
        neither.performance_adjustment = None;
        let config = config_from_typed(neither);
        let mut eq = TanklessWH::new(config.clone());
        eq.init(&config, &env()).unwrap();
        assert!(
            (eq.efficiency_factor - DEFAULT_EF).abs() < 1e-9,
            "neither procedure declared reads the {} default, got {}",
            DEFAULT_EF,
            eq.efficiency_factor
        );
    }

    fn typed_config() -> TanklessWaterHeaterConfig {
        TanklessWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            fuel_type: FuelType::Gas,
            energy_factor: Some(0.8),
            uniform_energy_factor: None,
            heating_capacity_w: Some(30_000.0),
            setpoint_c: Some(50.0),
            fixture_delivery_temp_c: None,
            parasitic_power_w: Some(7.38),
            performance_adjustment: None,
            inlet_temp_c: Some(20.0),
            draw_flow_rate_kg_s: Some(0.2),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            avg_water_draw_l_per_day: None,
            zone_type: None,
            min_flow_kg_s: None,
            min_flow_gpm: None,
        }
    }

    fn config() -> EquipmentConfig {
        config_from_typed(typed_config())
    }

    #[test]
    fn the_release_restores_the_configured_setpoint() {
        use hares_types::ControlSignal;
        let config = config();
        let mut eq = TanklessWH::new(config.clone());
        eq.init(&config, &env()).unwrap();
        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(55.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();
        assert_eq!(eq.setpoint_c, 55.0);
        eq.apply_signal(&ControlSignal::thermal_release()).unwrap();
        assert_eq!(eq.setpoint_c, 50.0);
    }

    /// The draw-volume observer bins by the civil hour: at 2026-01-31 23:30
    /// standard the bin is hour 23; with a +1 h DST offset the civil clock
    /// rolls to hour 0.
    #[test]
    fn civil_time_shifts_draw_volume_hour_bin() {
        let config = config();
        let mut eq = TanklessWH::new(config.clone());
        let mut env = env();
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid");
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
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

    /// Grid outage: an electric tankless heater cannot fire — cold water
    /// passes through unheated and the meter reads zero (energy-balance
    /// consistency). Heating resumes once the grid is restored.
    #[test]
    fn grid_outage_stops_electric_tankless_heating_until_restoration() {
        let mut typed = typed_config();
        typed.fuel_type = FuelType::Electric;
        typed.energy_factor = Some(0.95);
        let config = config_from_typed(typed);
        let mut eq = TanklessWH::new(config.clone());
        let mut env = env();
        eq.init(&config, &env).unwrap();

        env.grid.voltage_pu = 0.0;
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.load_power_w, 0.0,
            "no electric draw during outage"
        );
        assert_eq!(eq.telemetry().get(tk::THERMAL_OUTPUT_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::FUEL_INPUT_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::OPERATING_MODE), Some(0.0));
        // Cold water passes through: outlet equals inlet.
        assert_eq!(eq.telemetry().get(tk::OUTLET_TEMP_C), Some(20.0));

        env.grid.voltage_pu = 1.0;
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            ports.electrical.load_power_w > 0.0,
            "heating must resume after grid restoration"
        );
        assert_eq!(
            eq.telemetry().get(tk::OUTLET_TEMP_C),
            Some(50.0),
            "within capacity, restored unit delivers setpoint temperature"
        );
    }

    #[test]
    fn partial_bus_availability_scales_electric_heat_and_input_together() {
        let mut typed = typed_config();
        typed.fuel_type = FuelType::Electric;
        typed.energy_factor = Some(0.95);
        let config = config_from_typed(typed);
        let run = |state: &EnvironmentState| {
            let mut eq = TanklessWH::new(config.clone());
            eq.init(&config, state).unwrap();
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(state, Duration::from_secs(60), &mut ports).unwrap();
            (eq, ports)
        };

        let full = run(&env());
        let mut transfer_env = env();
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        let full_thermal = full.0.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let full_input = full.0.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        assert!(full_thermal > 0.0 && full_input > 0.0);
        for (actual, expected, quantity) in [
            (
                partial.0.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap(),
                full_thermal * 0.5,
                "thermal output",
            ),
            (
                partial.0.telemetry().get(tk::FUEL_INPUT_W).unwrap(),
                full_input * 0.5,
                "electric input",
            ),
            (
                partial.1.electrical.load_power_w,
                full.1.electrical.load_power_w * 0.5,
                "port draw",
            ),
        ] {
            assert!(
                (actual - expected).abs() < 1e-9 * expected.abs().max(1.0),
                "{quantity} must follow the energized fraction: expected {expected}, got {actual}"
            );
        }
        let expected_unserved = full.1.electrical.load_power_w - partial.1.electrical.load_power_w;
        assert!(
            (partial.1.electrical.switchover_unserved_w - expected_unserved).abs() < 1e-9,
            "the unserved sideband must close the electrical split"
        );
    }

    /// Grid outage: a gas tankless keeps firing (fuel-side heat is
    /// unaffected) but its ignition-controller electric parasitic is lost.
    #[test]
    fn grid_outage_gas_tankless_keeps_firing_without_parasitic() {
        let config = config();
        let mut eq = TanklessWH::new(config.clone());
        let mut env = env();
        eq.init(&config, &env).unwrap();

        env.grid.voltage_pu = 0.0;
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let thermal_w = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        assert!(
            thermal_w > 0.0,
            "gas burner must keep firing during an outage"
        );
        assert!(eq.telemetry().get(tk::FUEL_INPUT_W).unwrap() > thermal_w);
        assert_eq!(
            ports.electrical.load_power_w, 0.0,
            "ignition-controller parasitic must be lost during the outage"
        );
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(0.0));
    }

    /// Build a config that also sets max_thermal_power_w explicitly.
    fn config_with_capacity(max_thermal_power_w: f64) -> EquipmentConfig {
        let mut cfg = typed_config();
        cfg.heating_capacity_w = Some(max_thermal_power_w);
        config_from_typed(cfg)
    }

    #[test]
    fn port_declarations_and_telemetry_contract_match_fuel_type() {
        let gas = TanklessWH::new(config());
        assert_eq!(gas.ports().len(), 3);
        assert!(gas.ports().contains(&PortDeclaration::fluid(
            DHW_DEMAND_LOOP,
            hares_types::FluidType::Water
        )));
        assert!(
            gas.ports().contains(&PortDeclaration::fuel())
                || gas.ports().contains(&PortDeclaration::electrical()),
            "tankless gas config must declare at least one energy port"
        );

        let mut electric_cfg = typed_config();
        electric_cfg.fuel_type = FuelType::Electric;
        electric_cfg.energy_factor = Some(0.95);
        let electric_cfg = config_from_typed(electric_cfg);
        let electric = TanklessWH::new(electric_cfg.clone());
        assert_eq!(electric.ports().len(), 2);
        assert!(electric.ports().contains(&PortDeclaration::electrical()));
        assert!(electric.ports().contains(&PortDeclaration::fluid(
            DHW_DEMAND_LOOP,
            hares_types::FluidType::Water
        )));

        let mut eq = TanklessWH::new(electric_cfg.clone());
        eq.init(&electric_cfg, &env()).unwrap();
        step_once(&mut eq);
        assert_eq!(
            eq.telemetry().len(),
            eq.descriptor().telemetry_fields.len(),
            "tankless telemetry map must match declared telemetry schema"
        );
    }

    fn step_once(eq: &mut TanklessWH) -> PortSlots {
        let mut ports = PortSlots::default();
        eq.step(&env(), Duration::from_secs(60), &mut ports)
            .unwrap();
        ports
    }

    // --- Existing regression tests (must continue passing) ---

    #[test]
    fn thermal_output_and_fuel_input_follow_exact_formula() {
        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env(), Duration::from_secs(60), &mut ports)
            .unwrap();

        let expected_thermal = 0.2 * CP_LIQUID_WATER_J_KG_K * (40.6 - 20.0);
        let expected_input = expected_thermal / 0.8;

        assert!(
            (eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() - expected_thermal).abs() < 1e-6
        );
        assert!((eq.telemetry().get(tk::FUEL_INPUT_W).unwrap() - expected_input).abs() < 1e-6);
        assert!((ports.fuel.get(hares_types::FuelType::Gas) - expected_input).abs() < 1e-6);
    }

    /// When the tankless WH is off (mode override), outlet_temp_c must equal
    /// inlet_temp_c rather than the setpoint temperature.
    #[test]
    fn outlet_temp_equals_inlet_when_off() {
        use hares_types::{ControlSignal, OperatingMode};

        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env(), Duration::from_secs(60), &mut ports)
            .unwrap();

        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();
        assert_eq!(
            outlet, 20.0,
            "outlet_temp_c must equal inlet_temp_c (20.0) when off, got {outlet}"
        );
        assert_eq!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap(),
            0.0,
            "thermal_output_w must be zero when off"
        );
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the tankless heater back to its own control and it fires on
    /// the next draw.
    #[test]
    fn mode_release_returns_the_heater_to_its_own_control() {
        use hares_types::{ControlSignal, OperatingMode};

        let config = config();
        let mut eq = TanklessWH::new(config.clone());
        eq.init(&config, &env()).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();

        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env(), Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            eq.telemetry().get(tk::OUTLET_TEMP_C),
            Some(50.0),
            "the released heater must deliver its setpoint on a draw again"
        );
    }

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` (presence rules and the
    /// mode/flow guard). Pre-fix, the restore published
    /// `CoreOutput::default()` — all fields `None` against the declared
    /// capabilities (ELECTRIC/REACTIVE/HAS_MODE, plus FUEL for gas units).
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        let mut p = PortSlots::default();
        eq.step(&env(), Duration::from_secs(60), &mut p).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = TanklessWH::new(config());
        restored.init(&config(), &env()).unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a tankless WH checkpoint must restore a contract-valid output");
    }

    #[test]
    fn state_round_trip_preserves_dr_state() {
        use hares_types::{ControlSignal, DRLevel};

        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: Some(300.0),
        })
        .unwrap();

        let saved = eq.save_state().unwrap();

        let mut restored = TanklessWH::new(config());
        restored.init(&config(), &env()).unwrap();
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

    /// Checkpoint round-trip: REACTIVE_POWER_KVAR telemetry must survive
    /// save_state/load_state exactly (bit-for-bit), mirroring the persistence
    /// of PARASITIC_ELECTRIC_W and other per-step telemetry.
    #[test]
    fn state_round_trip_preserves_reactive_power_var() {
        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        let mut p = PortSlots::default();
        eq.step(&env(), Duration::from_secs(60), &mut p).unwrap();
        let pre_save = eq
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("REACTIVE_POWER_KVAR telemetry present");

        let state = eq.save_state().unwrap();

        let mut restored = TanklessWH::new(config());
        restored.init(&config(), &env()).unwrap();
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

    /// DR GridEmergency sets dr_load_fraction=0.0, which disables the tankless WH.
    /// Even with active draw flow, thermal output must be zero.
    #[test]
    fn tankless_dr_grid_emergency_forces_off() {
        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        let mut p_before = PortSlots::default();
        eq.step(&env(), Duration::from_secs(60), &mut p_before)
            .unwrap();
        assert!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0) > 0.0,
            "must be producing heat before DR is applied"
        );

        let mut eq2 = TanklessWH::new(config());
        eq2.init(&config(), &env()).unwrap();
        eq2.apply_control(&hares_types::ControlSignal::DemandResponse {
            level: hares_types::DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();
        assert_eq!(
            eq2.dr_load_fraction, 0.0,
            "GridEmergency must set dr_load_fraction to 0"
        );

        let mut p = PortSlots::default();
        eq2.step(&env(), Duration::from_secs(60), &mut p).unwrap();

        assert_eq!(
            eq2.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(1.0),
            0.0,
            "thermal output must be zero during GridEmergency"
        );
        assert_eq!(
            eq2.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(1.0),
            0.0,
            "fuel input must be zero during GridEmergency"
        );
        assert_eq!(
            p.fuel.get(hares_types::FuelType::Gas),
            0.0,
            "fuel port must report zero consumption during GridEmergency"
        );
    }

    /// The DR duration is a timestep's clock, not a control pass's: the
    /// thermal pipeline runs `update_control` twice per step, so a
    /// countdown that lives there burns two timesteps of the event per
    /// step. A 4-step (240 s at 60 s) GridEmergency must hold the burner
    /// off for the four steps its duration names, and the step after must
    /// fire on the standing draw.
    #[test]
    fn dr_duration_advances_once_per_timestep_not_per_control_pass() {
        let cfg = config();
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        eq.apply_control(&hares_types::ControlSignal::DemandResponse {
            level: hares_types::DRLevel::GridEmergency,
            duration_s: Some(240.0),
        })
        .unwrap();

        for step in 0..4 {
            eq.update_control(&env());
            eq.update_control(&env());
            let mut p = PortSlots::default();
            eq.step(&env(), Duration::from_secs(60), &mut p).unwrap();
            let heat_w = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(f64::NAN);
            assert_eq!(
                heat_w, 0.0,
                "step {step}: the event's four named steps must all hold the \
                 burner off, got {heat_w} W"
            );
        }

        eq.update_control(&env());
        eq.update_control(&env());
        let mut p = PortSlots::default();
        eq.step(&env(), Duration::from_secs(60), &mut p).unwrap();
        let heat_w = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);
        assert!(
            heat_w > 0.0,
            "the event is over: the standing draw must fire the burner, got {heat_w} W"
        );
    }

    /// DR Critical sets dr_load_fraction=0.5. An external LoadFraction(0.5) sets
    /// ctrl_load_fraction=0.5. These two fields compound multiplicatively in the duty
    /// calculation: duty = duty_cycle * dr_load_fraction * ctrl_load_fraction.
    #[test]
    fn dr_and_external_load_fraction_compound_correctly() {
        let mut eq_dr = TanklessWH::new(config());
        eq_dr.init(&config(), &env()).unwrap();
        eq_dr
            .apply_control(&hares_types::ControlSignal::DemandResponse {
                level: hares_types::DRLevel::Critical,
                duration_s: None,
            })
            .unwrap();
        assert_eq!(
            eq_dr.dr_load_fraction, 0.5,
            "Critical must set dr_load_fraction to 0.5"
        );
        assert!(
            (eq_dr.ctrl_load_fraction - 1.0).abs() < 1e-9,
            "ctrl_load_fraction must be unchanged (1.0) after DemandResponse; got {}",
            eq_dr.ctrl_load_fraction
        );

        let mut eq_compound = TanklessWH::new(config());
        eq_compound.init(&config(), &env()).unwrap();
        eq_compound
            .apply_control(&hares_types::ControlSignal::DemandResponse {
                level: hares_types::DRLevel::Critical,
                duration_s: None,
            })
            .unwrap();
        eq_compound
            .apply_control(&hares_types::ControlSignal::LoadFraction { fraction: 0.5 })
            .unwrap();

        assert_eq!(
            eq_compound.dr_load_fraction, 0.5,
            "dr_load_fraction must be 0.5 after Critical DR"
        );
        assert!(
            (eq_compound.ctrl_load_fraction - 0.5).abs() < 1e-9,
            "ctrl_load_fraction must be 0.5 after LoadFraction(0.5); got {}",
            eq_compound.ctrl_load_fraction
        );

        let effective_duty =
            eq_compound.duty_cycle * eq_compound.dr_load_fraction * eq_compound.ctrl_load_fraction;
        assert!(
            (effective_duty - 0.25).abs() < 1e-9,
            "compound duty before step must be 0.25 (dr=0.5 * ctrl=0.5); got {effective_duty:.4}"
        );
    }

    // --- New capacity-limiting tests ---

    /// Normal operation: demand is within capacity, so setpoint is delivered.
    /// Config: flow=0.2 kg/s, delta_T to the 40.6 C fixture target = 20.6 K
    /// → demand = 0.2*CP_LIQUID_WATER*20.6 ≈ 17,222 W.
    /// With max_thermal_power_w=30,000 W this is within capacity.
    #[test]
    fn normal_operation_within_capacity_delivers_setpoint() {
        // demand_w = 0.2 * CP_LIQUID_WATER_J_KG_K * 20.6 ≈ 17,222 W < 30,000 W capacity
        let cap = config_with_capacity(30_000.0);
        let mut eq = TanklessWH::new(cap.clone());
        eq.init(&cap, &env()).unwrap();

        step_once(&mut eq);

        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();
        let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let fuel = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let expected_thermal = 0.2 * CP_LIQUID_WATER_J_KG_K * 20.6;

        assert!(
            (outlet - 50.0).abs() < 1e-6,
            "outlet must equal setpoint (50°C) when within capacity, got {outlet}"
        );
        assert!(
            (thermal - expected_thermal).abs() < 1e-6,
            "thermal output must match demand {expected_thermal:.1} W, got {thermal:.1}"
        );
        assert!(
            (fuel - expected_thermal / 0.8).abs() < 1e-6,
            "fuel input must be thermal/efficiency"
        );
    }

    /// Over-capacity: flow rate is high enough that demand exceeds rated capacity.
    /// Config: flow=1.0 kg/s, delta_T=30 K → demand = 1.0*CP_LIQUID_WATER*30 ≈ 125,280 W.
    /// With max_thermal_power_w=20,000 W, output clamps at 20,000 W.
    #[test]
    fn over_capacity_clamps_output_and_reduces_outlet_temp() {
        // 1.0 kg/s → demand = 1.0 * CP_LIQUID_WATER_J_KG_K * 30 >> 20,000 W capacity
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(1.0);
        typed.heating_capacity_w = Some(20_000.0);
        let cap = config_from_typed(typed);

        let mut eq = TanklessWH::new(cap.clone());
        eq.init(&cap, &env()).unwrap();

        step_once(&mut eq);

        let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let fuel = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();

        // Thermal output must be clamped at capacity.
        assert!(
            (thermal - 20_000.0).abs() < 1e-6,
            "thermal must be clamped at 20,000 W, got {thermal:.1}"
        );
        // Fuel input = capacity / efficiency.
        assert!(
            (fuel - 20_000.0 / 0.8).abs() < 1e-6,
            "fuel input must equal capacity/efficiency = {:.1} W, got {fuel:.1}",
            20_000.0_f64 / 0.8
        );
        // Outlet temperature must be below setpoint.
        assert!(
            outlet < 50.0,
            "outlet temp must be below setpoint (50°C) when over-capacity, got {outlet}"
        );
        // Outlet temperature formula: T_out = T_in + Q_max / (m_dot * c_p)
        let expected_outlet = 20.0 + 20_000.0 / (1.0 * CP_LIQUID_WATER_J_KG_K);
        assert!(
            (outlet - expected_outlet).abs() < 1e-6,
            "outlet temp must be {expected_outlet:.4}°C, got {outlet:.4}"
        );
        // Outlet must be above inlet (heater is still adding heat).
        assert!(
            outlet > 20.0,
            "outlet must be above inlet (20°C), got {outlet}"
        );
    }

    /// Zero flow: no thermal output and no fuel consumption in any mode.
    #[test]
    fn zero_flow_produces_no_output_and_no_fuel() {
        let mut typed = typed_config();
        typed.fuel_type = FuelType::Electric;
        typed.energy_factor = Some(0.95);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        let ports = step_once(&mut eq);

        assert_eq!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap(),
            0.0,
            "zero flow must produce zero thermal output"
        );
        assert_eq!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap(),
            0.0,
            "zero flow must produce zero fuel input"
        );
        assert_eq!(
            ports.electrical.load_power_w, 0.0,
            "zero flow must produce zero electrical draw"
        );
    }

    /// Fuel consumption (input power) must never exceed max_input_power_w = capacity / efficiency.
    #[test]
    fn fuel_input_never_exceeds_max_input_power() {
        // Very high flow to force over-capacity.
        let mut typed = typed_config();
        typed.setpoint_c = Some(60.0);
        typed.inlet_temp_c = Some(5.0);
        typed.draw_flow_rate_kg_s = Some(5.0);
        typed.energy_factor = Some(0.85);
        typed.heating_capacity_w = Some(25_000.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        step_once(&mut eq);

        let fuel = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let max_input_w = 25_000.0 / 0.85;

        assert!(
            fuel <= max_input_w + 1e-6,
            "fuel_input_w ({fuel:.2} W) must not exceed max_input_power_w ({max_input_w:.2} W)"
        );
    }

    /// Very low flow rate: demand is well within capacity, setpoint delivered.
    #[test]
    fn very_low_flow_rate_within_capacity() {
        // 0.001 kg/s → demand = 0.001 * CP_LIQUID_WATER_J_KG_K * 30 ≈ 125.4 W, well below 20 kW capacity
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.001_f64);
        typed.energy_factor = Some(0.9);
        typed.heating_capacity_w = Some(20_000.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        step_once(&mut eq);

        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();
        assert!(
            (outlet - 50.0).abs() < 1e-6,
            "very low flow must still deliver setpoint (50°C), got {outlet}"
        );
    }

    /// Exactly at capacity boundary: tempered demand == capacity → outlet == setpoint.
    #[test]
    fn at_capacity_boundary_delivers_setpoint() {
        // Construct capacity from the hot-side demand's own floating-point
        // operations, keeping the <= comparison at its floating-point boundary.
        let m_dot = 20_000.0 / (CP_LIQUID_WATER_J_KG_K * (40.6 - 20.0));
        let hot_draw_kg_s = m_dot * ((40.6 - 20.0) / (50.0 - 20.0));
        let capacity_w = hot_draw_kg_s * CP_LIQUID_WATER_J_KG_K * (50.0 - 20.0);

        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(m_dot);
        typed.energy_factor = Some(0.9);
        typed.heating_capacity_w = Some(capacity_w);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        step_once(&mut eq);

        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();
        let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();

        assert!(
            (outlet - 50.0).abs() < 1e-6,
            "at-boundary demand must deliver setpoint (50°C), got {outlet}"
        );
        assert!(
            (thermal - capacity_w).abs() < 1e-6,
            "thermal output must equal capacity ({capacity_w} W), got {thermal}"
        );
    }

    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        use hares_types::ControlSignal;

        // The arm silently clamps an out-of-domain LoadFraction into [0, 1]
        // and accepts any finite setpoint — the DutyCycle arm in this same
        // file rejects out-of-domain values, and the central validator
        // rejects both signals on the checked path, so the same garbage must
        // not silently become a different constraint here.
        let cfg = config();
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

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

    /// Over-capacity with duty cycle < 1: time-averaged output = max_power * duty.
    /// But outlet temperature uses full rated power (heater fires at 100% during on-phase).
    #[test]
    fn over_capacity_with_reduced_duty_cycle() {
        use hares_types::ControlSignal;

        // flow=1.0 kg/s, delta_T=30 K → unclamped demand = 125,490 W
        // max capacity = 20,000 W, duty=0.5 → time-averaged output = 10,000 W
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(1.0);
        typed.energy_factor = Some(0.8);
        typed.heating_capacity_w = Some(20_000.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: None,
            component: None,
        })
        .unwrap();

        step_once(&mut eq);

        let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();
        let effective_capacity = 20_000.0 * 0.5;

        assert!(
            (thermal - effective_capacity).abs() < 1e-6,
            "thermal must clamp at effective capacity {effective_capacity} W (duty=0.5), got {thermal}"
        );
        assert!(
            outlet < 50.0,
            "outlet must be below setpoint when over effective capacity, got {outlet}"
        );
        // Outlet uses FULL rated power (20 kW), not duty-scaled -- heater fires at 100% during on-phase
        let expected_outlet = 20.0 + 20_000.0 / (1.0 * CP_LIQUID_WATER_J_KG_K);
        assert!(
            (outlet - expected_outlet).abs() < 1e-6,
            "outlet temp must use full rated power: {expected_outlet:.4}°C, got {outlet:.4}"
        );
    }

    /// Over-capacity outlet temperature uses instantaneous rated power, not duty-scaled power.
    /// OCHRE reference: outlet formula uses `capacity_rated`, not `capacity_rated * duty`.
    /// Setup: rated=20 kW, duty=0.5, flow=0.5 kg/s, inlet=20°C.
    /// Expected outlet = 20 + 20000 / (0.5 * CP_LIQUID_WATER_J_KG_K) ≈ 29.56°C (not 24.78°C from 10 kW).
    #[test]
    fn over_capacity_outlet_temp_uses_instantaneous_power() {
        use hares_types::ControlSignal;

        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.5);
        typed.heating_capacity_w = Some(20_000.0);
        typed.energy_factor = Some(0.8);
        typed.inlet_temp_c = Some(20.0);
        typed.setpoint_c = Some(51.666_666_7);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: None,
            component: None,
        })
        .unwrap();

        step_once(&mut eq);

        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();
        let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();

        // Time-averaged output = rated * duty = 10,000 W
        assert!(
            (thermal - 10_000.0).abs() < 1e-6,
            "time-averaged thermal must be 10,000 W (rated * duty), got {thermal}"
        );
        // Outlet uses full 20 kW instantaneous, not duty-scaled 10 kW
        let expected_outlet = 20.0 + 20_000.0 / (0.5 * CP_LIQUID_WATER_J_KG_K);
        let wrong_outlet = 20.0 + 10_000.0 / (0.5 * CP_LIQUID_WATER_J_KG_K);
        assert!(
            (outlet - expected_outlet).abs() < 1e-4,
            "outlet must use instantaneous rated power: {expected_outlet:.4}°C, got {outlet:.4}°C (wrong duty-scaled would be {wrong_outlet:.4}°C)"
        );
    }

    /// PowerLimit signal reduces max_thermal_power_w and caps fuel consumption accordingly.
    #[test]
    fn power_limit_signal_caps_fuel_input() {
        use hares_types::ControlSignal;

        // High-flow config to ensure we are in the over-capacity regime.
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(1.0);
        typed.energy_factor = Some(0.8);
        typed.heating_capacity_w = Some(20_000.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        // Limit input power to 10 kW → thermal limit = 10,000 * 0.8 = 8,000 W
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 10.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();

        step_once(&mut eq);

        let fuel = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        assert!(
            fuel <= 10_000.0 + 1e-6,
            "fuel input ({fuel:.1} W) must not exceed 10,000 W limit"
        );
    }

    /// PowerLimit + over-capacity: outlet temperature uses effective_max_w,
    /// not the full rated_thermal_power_w. A PowerLimit signal reduces the
    /// burner's firing rate, so the instantaneous outlet temperature during
    /// the on-phase must reflect the limited thermal power, not nameplate rating.
    #[test]
    fn power_limit_over_capacity_outlet_temp_uses_effective_max_w() {
        use hares_types::ControlSignal;

        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(1.0);
        typed.energy_factor = Some(0.8);
        typed.heating_capacity_w = Some(20_000.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        // PowerLimit { max_power_w: 5.0 } → thermal limit = 5,000 * 0.8 = 4,000 W.
        // With flow=1.0 kg/s, delta_T demands exceed 4,000 W → over-capacity.
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 5000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();

        step_once(&mut eq);

        let outlet = eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap();
        let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let fuel = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap();

        // effective_max_w = min(20_000, 4_000) = 4_000 W
        let effective_max = 4_000.0;
        // Time-averaged thermal output = effective_max * duty (duty=1.0) = 4,000 W
        assert!(
            (thermal - effective_max).abs() < 1e-6,
            "thermal output must equal effective_max_w {effective_max} W, got {thermal}"
        );
        // Fuel input = thermal / efficiency = 4,000 / 0.8 = 5,000 W
        assert!(
            fuel <= 5_000.0 + 1e-6,
            "fuel input ({fuel:.1} W) must not exceed 5,000 W (5 kW limit / 0.8 eff)"
        );
        // Outlet temp uses effective_max_w (4,000 W), not rated 20,000 W:
        // correct = 20.0 + 4000.0 / (1.0 * CP) ≈ 20.96 °C
        // wrong   = 20.0 + 20000.0 / (1.0 * CP) ≈ 24.78 °C
        let expected_outlet = 20.0 + effective_max / (1.0 * CP_LIQUID_WATER_J_KG_K);
        assert!(
            (outlet - expected_outlet).abs() < 1e-6,
            "outlet temp must use effective_max_w ({effective_max} W): expected {expected_outlet:.4}°C, got {outlet:.4}°C"
        );
    }

    /// Gas tankless always draws parasitic_power_w electrically, even when burner is off.
    #[test]
    fn gas_parasitic_electric_draw_present_when_burner_off() {
        use hares_types::{ControlSignal, OperatingMode};

        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        // Force the burner off; parasitic standby draw should still appear.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();

        let ports = step_once(&mut eq);

        assert_eq!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap(),
            0.0,
            "thermal output must be zero when off"
        );
        assert_eq!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap(),
            0.0,
            "fuel input must be zero when burner is off"
        );
        assert_eq!(
            ports.fuel.get(hares_types::FuelType::Gas),
            0.0,
            "gas fuel port must be zero when burner is off"
        );
        // Parasitic electric draw must be non-zero even when off.
        let parasitic_w = 7.38;
        assert!(
            (ports.electrical.load_power_w - parasitic_w).abs() < 1.0,
            "gas standby parasitic electric must be {parasitic_w:.3} W, got {}",
            ports.electrical.load_power_w
        );
    }

    /// Gas tankless draws parasitic_power_w electrically even while burner is firing.
    #[test]
    fn gas_parasitic_electric_draw_present_when_burner_firing() {
        let mut eq = TanklessWH::new(config());
        eq.init(&config(), &env()).unwrap();

        let ports = step_once(&mut eq);

        // Burner should be on (flow > 0, enabled).
        assert!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() > 0.0,
            "burner must be producing heat in this test"
        );

        // Electrical port carries exactly the parasitic draw for a combustion unit.
        let parasitic_w = 7.38;
        assert_eq!(
            ports.electrical.load_power_w, parasitic_w,
            "gas electrical draw must equal parasitic_power_w ({parasitic_w:.6} W)"
        );
        // Fuel port must still have the burner consumption.
        assert!(
            ports.fuel.get(hares_types::FuelType::Gas) > 0.0,
            "gas fuel consumption must be positive when burner fires"
        );
    }

    /// Gas parasitic_power_w is configurable from config.
    #[test]
    fn gas_parasitic_power_configurable() {
        use hares_types::{ControlSignal, OperatingMode};

        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.2);
        typed.energy_factor = Some(0.8);
        typed.parasitic_power_w = Some(15.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        // Force off to isolate just the parasitic draw.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();

        let ports = step_once(&mut eq);

        assert!(
            (ports.electrical.load_power_w - 15.0).abs() < 1.0,
            "configured parasitic 15 W must appear in electrical port, got {}",
            ports.electrical.load_power_w
        );
    }

    /// PowerLimit is transient: it resets after each step. After a step without
    /// reapplying PowerLimit, the unit should deliver full rated capacity.
    #[test]
    fn power_limit_resets_after_step() {
        use hares_types::ControlSignal;

        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(1.0);
        typed.energy_factor = Some(0.8);
        typed.heating_capacity_w = Some(20_000.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        // Apply PowerLimit → step → limit active
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 5000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        step_once(&mut eq);
        let thermal_limited = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();

        // Step again WITHOUT reapplying PowerLimit → full capacity restored
        step_once(&mut eq);
        let thermal_full = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();

        assert!(
            thermal_full > thermal_limited,
            "after PowerLimit reset, thermal should increase: limited={thermal_limited}, full={thermal_full}"
        );
        assert!(
            (thermal_full - 20_000.0).abs() < 1e-6,
            "full capacity should be rated 20 kW, got {thermal_full}"
        );
    }

    /// PowerLimit survives checkpoint (as transient = None after restore, which is correct:
    /// power limits are per-step signals that must be reapplied each step).
    #[test]
    fn power_limit_is_transient_across_checkpoint() {
        use hares_types::ControlSignal;

        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(1.0);
        typed.energy_factor = Some(0.8);
        typed.heating_capacity_w = Some(20_000.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        // Apply power limit, save, restore
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 5000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();

        let state = eq.save_state().unwrap();
        let mut restored = TanklessWH::new(cfg.clone());
        restored.init(&cfg, &env()).unwrap();
        restored.load_state(&state).unwrap();

        // Restored unit should use full rated capacity (power limit is transient)
        step_once(&mut restored);
        let thermal = restored.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        assert!(
            (thermal - 20_000.0).abs() < 1e-6,
            "after restore, full rated capacity should apply: got {thermal}"
        );
    }

    /// Electric tankless must not have any parasitic draw (combustion-only feature).
    #[test]
    fn electric_tankless_has_no_parasitic_draw_when_off() {
        use hares_types::{ControlSignal, OperatingMode};

        let mut typed = typed_config();
        typed.fuel_type = FuelType::Electric;
        typed.energy_factor = Some(0.95);
        typed.draw_flow_rate_kg_s = Some(0.2);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();

        let ports = step_once(&mut eq);

        assert_eq!(
            ports.electrical.load_power_w, 0.0,
            "electric tankless must draw zero when off (no parasitic)"
        );
    }

    /// Verify the tankless WH reads mains temp from canonical weather
    /// rather than the configured inlet temperature.
    ///
    /// Two environments with different mains temps (5°C vs 25°C) injected via
    /// `weather.mains_temp_c` must produce different thermal outputs: a colder
    /// inlet requires more energy to reach setpoint.
    #[test]
    fn tankless_wh_uses_dynamic_mains_temp_from_environment() {
        let cfg = {
            let mut typed = typed_config();
            typed.heating_capacity_w = Some(60_000.0);
            typed.energy_factor = Some(0.9);
            typed.draw_flow_rate_kg_s = Some(0.2);
            // inlet_temp_c is the configured default; the dynamic value should override it.
            config_from_typed(typed)
        };

        let cold_env = env_with_mains(5.0);
        let warm_env = env_with_mains(25.0);

        let mut eq_cold = TanklessWH::new(cfg.clone());
        eq_cold.init(&cfg, &cold_env).unwrap();
        let mut ports_cold = PortSlots::default();
        eq_cold
            .step(&cold_env, Duration::from_secs(60), &mut ports_cold)
            .unwrap();
        let thermal_cold = eq_cold.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);

        let mut eq_warm = TanklessWH::new(cfg.clone());
        eq_warm.init(&cfg, &warm_env).unwrap();
        let mut ports_warm = PortSlots::default();
        eq_warm
            .step(&warm_env, Duration::from_secs(60), &mut ports_warm)
            .unwrap();
        let thermal_warm = eq_warm.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);

        assert!(
            thermal_cold > thermal_warm,
            "cold inlet (5°C) must require more thermal energy than warm inlet (25°C); \
             cold={thermal_cold:.1}W warm={thermal_warm:.1}W"
        );

        // Verify the values align with exact physics: Q = m_dot * Cp * (T_fix - Tinlet)
        let cp = CP_LIQUID_WATER_J_KG_K;
        let m_dot = 0.2_f64;
        let t_fix = 40.6_f64;
        let expected_cold = m_dot * cp * (t_fix - 5.0);
        let expected_warm = m_dot * cp * (t_fix - 25.0);
        assert!(
            (thermal_cold - expected_cold).abs() < 1.0,
            "thermal output with 5°C inlet must be ≈{expected_cold:.1}W, got {thermal_cold:.1}W"
        );
        assert!(
            (thermal_warm - expected_warm).abs() < 1.0,
            "thermal output with 25°C inlet must be ≈{expected_warm:.1}W, got {thermal_warm:.1}W"
        );
    }

    /// The serde default for `WeatherState.mains_temp_c` must be 10°C (ASHRAE/EnergyPlus US annual
    /// average), not 15°C.  When deserializing a JSON object that omits `mains_temp_c`, the field
    /// must default to 10.0.
    #[test]
    fn default_mains_temp_c_is_10() {
        let json = serde_json::json!({
            "outdoor_temp_c": 5.0,
            "outdoor_humidity_ratio": 0.005,
            "outdoor_wet_bulb_c": 3.0,
            "outdoor_enthalpy_j_kg": 15000.0,
            "wind_speed_m_s": 2.0,
            "wind_dir_deg": 180.0,
            "ground_temp_c": 8.0,
            "sky_temp_c": 2.0,
            "pressure_kpa": 101.3,
            "solar_irradiance": [],
            "ghi_w_m2": 0.0,
            "dni_w_m2": 0.0,
            "dhi_w_m2": 0.0
        });
        let w: hares_types::WeatherState =
            serde_json::from_value(json).expect("deserialize WeatherState without mains_temp_c");
        assert!(
            (w.mains_temp_c - 10.0).abs() < f64::EPSILON,
            "WeatherState serde default mains_temp_c must be 10.0, got {}",
            w.mains_temp_c
        );
    }

    /// Direct typed construction has no bedroom count from which to resolve
    /// the HPXML standby default, so an absent parasitic means no draw.
    #[test]
    fn absent_combustion_parasitic_defaults_to_zero_for_typed_construction() {
        let mut typed = typed_config();
        typed.parasitic_power_w = None;
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = config_from_typed(typed);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        let ports = step_once(&mut eq);

        assert_eq!(ports.electrical.load_power_w, 0.0);
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(0.0));
    }

    /// Parasitic power is passed through directly from config.
    #[test]
    fn gas_parasitic_power_passed_through() {
        let mut typed = typed_config();
        typed.fuel_type = FuelType::Gas;
        typed.parasitic_power_w = Some(10.0);
        typed.draw_flow_rate_kg_s = Some(0.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        let ports = step_once(&mut eq);
        assert!(
            (ports.electrical.load_power_w - 10.0).abs() < 1.0,
            "parasitic power must be 10 W, got {} W",
            ports.electrical.load_power_w
        );
    }

    // --- Minimum flow threshold tests ---

    /// With min_flow_kg_s = 0.03, flow of 0.02 kg/s is below the threshold
    /// and must produce zero thermal output.
    #[test]
    fn flow_below_min_threshold_produces_zero_thermal_output() {
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.02);
        typed.min_flow_kg_s = Some(0.03);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        step_once(&mut eq);

        assert_eq!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap(),
            0.0,
            "flow 0.02 kg/s below min_flow_kg_s=0.03 must produce zero thermal output"
        );
        assert_eq!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap(),
            0.0,
            "flow 0.02 kg/s below min_flow_kg_s=0.03 must produce zero fuel input"
        );
    }

    /// With min_flow_kg_s = 0.03, a 0.05 kg/s mixed draw whose tempered hot
    /// fraction (0.05 * 20.6/30 ≈ 0.034 kg/s) exceeds the threshold must
    /// produce non-zero thermal output.
    #[test]
    fn flow_above_min_threshold_produces_thermal_output() {
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.05);
        typed.min_flow_kg_s = Some(0.03);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        step_once(&mut eq);

        assert!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() > 0.0,
            "a 0.05 kg/s draw above the min_flow_kg_s=0.03 hot threshold must produce non-zero thermal output"
        );
        assert!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap() > 0.0,
            "a 0.05 kg/s draw above the min_flow_kg_s=0.03 hot threshold must produce non-zero fuel input"
        );
    }

    /// When min_flow_kg_s is not specified (default 0.0), a very small
    /// positive flow must still produce thermal output (backward compatibility).
    #[test]
    fn default_min_flow_threshold_allows_any_positive_flow() {
        // 0.001 kg/s is a tiny flow — with default threshold 0.0 it must still fire.
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.001);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        step_once(&mut eq);

        assert!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() > 0.0,
            "default min_flow_kg_s=0.0 must allow tiny positive flows to fire"
        );
    }

    /// min_flow_gpm convenience input converts to kg/s and gates the burner
    /// the same as min_flow_kg_s. 0.5 GPM ≈ 0.0315 kg/s; flow 0.02 kg/s
    /// is below this threshold and must produce zero output.
    #[test]
    fn min_flow_gpm_convenience_input_gates_burner() {
        use hares_physics::constants::GALLONS_PER_MINUTE_TO_KG_PER_SECOND;

        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.02);
        typed.min_flow_gpm = Some(0.5);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        let threshold = 0.5 * GALLONS_PER_MINUTE_TO_KG_PER_SECOND;
        assert!(
            threshold > 0.02,
            "0.5 GPM ({threshold:.6} kg/s) must be above test flow 0.02 kg/s"
        );

        step_once(&mut eq);

        assert_eq!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap(),
            0.0,
            "flow 0.02 kg/s below min_flow_gpm=0.5 ({threshold:.6} kg/s) must produce zero output"
        );
    }

    /// When both min_flow_kg_s and min_flow_gpm are set, min_flow_kg_s takes
    /// precedence (it is the direct internal unit).
    #[test]
    fn min_flow_kg_s_takes_precedence_over_min_flow_gpm() {
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.02);
        typed.min_flow_kg_s = Some(0.01);
        typed.min_flow_gpm = Some(1.0);
        let cfg = config_from_typed(typed);

        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();

        step_once(&mut eq);

        assert!(
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() > 0.0,
            "flow 0.02 kg/s must fire when min_flow_kg_s=0.01 takes precedence"
        );
    }

    /// A tankless water heater in an HPXML location with no modeled zone
    /// carries the "other exterior" ambient placement instead of a zone id.
    /// The unit is on-demand with no tank, so its ambient placement has no
    /// per-step temperature read; the classification itself is the contract.
    #[test]
    fn tankless_ambient_source_for_other_exterior_location() {
        let mut typed = typed_config();
        typed.zone_id = None;
        typed.zone_type = Some("other exterior".to_string());
        let cfg = config_from_typed(typed);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        assert_eq!(
            eq.siting.ambient_location(),
            Some(AmbientLocation::OtherExterior),
            "init must resolve the classified ambient placement"
        );
        assert_eq!(eq.descriptor().zone, None);
        assert_eq!(
            eq.ambient_location(),
            None,
            "a tankless unit reads no ambient air, so it asks for none"
        );
    }

    /// The "outside" spelling classifies the same as "other exterior",
    /// case-insensitively.
    #[test]
    fn tankless_ambient_source_for_outside_location_spelling() {
        let mut typed = typed_config();
        typed.zone_id = None;
        typed.zone_type = Some("Outside".to_string());
        let cfg = config_from_typed(typed);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        assert_eq!(
            eq.siting.ambient_location(),
            Some(AmbientLocation::OtherExterior)
        );
        assert_eq!(eq.descriptor().zone, None);
    }

    #[test]
    fn tankless_errors_on_unresolved_zone_and_unclassified_location() {
        let mut typed = typed_config();
        typed.zone_id = None;
        typed.zone_type = Some("in between somewhere".to_string());
        let cfg = config_from_typed(typed);
        let mut eq = TanklessWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env())
            .expect_err("an unclassifiable location with no zone must fail init");
        let message = err.to_string();
        assert!(
            message.contains("Tankless"),
            "the error must name the water heater, got: {message}"
        );
        assert!(
            message.contains("in between somewhere"),
            "the error must name the unresolved zone_type, got: {message}"
        );
    }

    // --- Tempered fixture delivery physics ---

    /// Build a tankless config with the fields the tempering tests vary.
    fn tankless_for_test(
        setpoint_c: f64,
        draw_kg_s: f64,
        capacity_w: f64,
        fixture_delivery_temp_c: Option<f64>,
        appliance_draw_kg_s: Option<f64>,
    ) -> EquipmentConfig {
        let mut typed = typed_config();
        typed.setpoint_c = Some(setpoint_c);
        typed.draw_flow_rate_kg_s = Some(draw_kg_s);
        typed.heating_capacity_w = Some(capacity_w);
        typed.fixture_delivery_temp_c = fixture_delivery_temp_c;
        typed.appliance_draw_flow_rate_source = appliance_draw_kg_s.map(constant_schedule_source);
        config_from_typed(typed)
    }

    /// A serializable constant-valued schedule source: the internally tagged
    /// `ScheduleSourceConfig` cannot represent its bare-float `Constant`
    /// variant, so a flat daily profile carries the value instead.
    fn constant_schedule_source(value: f64) -> ScheduleSourceConfig {
        ScheduleSourceConfig::DailyProfile {
            weekday: [value; 24],
            weekend: [value; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        }
    }

    /// Step a unit once and return `(thermal_output_w, outlet_temp_c)`.
    fn stepped_output(eq: &mut TanklessWH, env: &EnvironmentState) -> (f64, f64) {
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(env, Duration::from_secs(60), &mut ports).unwrap();
        (
            eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap(),
            eq.telemetry().get(tk::OUTLET_TEMP_C).unwrap(),
        )
    }

    /// The tempered fixture load is the untempered "heat all flow to setpoint"
    /// load divided by the first-law ratio `(T_set - T_in)/(T_fix - T_in)`.
    #[test]
    fn fixture_tempering_reduces_thermal_load_by_the_first_law_ratio() {
        for (mains_c, expected_ratio) in [(28.08, 1.884), (22.06, 1.597), (17.05, 1.470)] {
            let env = env_with_mains(mains_c);
            let untempered = tankless_for_test(
                DEFAULT_SETPOINT_C,
                0.1,
                30_000.0,
                Some(DEFAULT_SETPOINT_C),
                None,
            );
            let tempered = tankless_for_test(DEFAULT_SETPOINT_C, 0.1, 30_000.0, None, None);
            let mut untempered_eq = TanklessWH::new(untempered.clone());
            untempered_eq.init(&untempered, &env).unwrap();
            let mut tempered_eq = TanklessWH::new(tempered.clone());
            tempered_eq.init(&tempered, &env).unwrap();
            let (untempered_w, _) = stepped_output(&mut untempered_eq, &env);
            let (tempered_w, _) = stepped_output(&mut tempered_eq, &env);
            let ratio = untempered_w / tempered_w;
            assert!(
                (ratio - expected_ratio).abs() < 1e-3,
                "mains {mains_c} C: untempered/tempered load must be {expected_ratio}, got {ratio}"
            );
        }
    }

    /// A fixture target at or above the setpoint cannot be reached by cold
    /// dilution, so tempering is inert: the full draw heats to setpoint.
    #[test]
    fn fixture_tempering_is_inert_when_the_target_is_at_or_above_setpoint() {
        let env = env_with_mains(20.0);
        let expected = 0.1 * CP_LIQUID_WATER_J_KG_K * (50.0 - 20.0);
        for fixture_delivery_temp_c in [Some(50.0), Some(60.0)] {
            let cfg = tankless_for_test(50.0, 0.1, 30_000.0, fixture_delivery_temp_c, None);
            let mut eq = TanklessWH::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
            assert!(
                (thermal_w - expected).abs() < 1e-6,
                "target {fixture_delivery_temp_c:?} must leave the load untempered: got {thermal_w}"
            );
            assert!((outlet_c - 50.0).abs() < 1e-6);
        }
    }

    /// The fixture draw is tempered but the appliance draw is not: the hot
    /// flow is `m_fix * tmv + m_app`, while the tracked draw volume is the
    /// full mixed flow.
    #[test]
    fn fixture_and_appliance_draws_mix_tempered_and_untempered() {
        let env = env_with_mains(20.0);
        let cfg = tankless_for_test(50.0, 0.1, 30_000.0, None, Some(0.02));
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // First-law value: the hot-side flow is
        // 0.1 * 20.6/30 + 0.02 = 0.088666... kg/s, delivering
        // 0.088666... * 4180 * 30 = 11,118.8 W.
        let thermal_w = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        assert!(
            (thermal_w - 11_118.8).abs() < 1e-6,
            "combined tempered fixture + untempered appliance draw must deliver 11,118.8 W, got {thermal_w}"
        );
        assert!(
            (eq.telemetry().get(tk::DRAW_FLOW_RATE_KG_S).unwrap() - 0.12).abs() < 1e-12,
            "the tracked draw volume is the full mixed flow"
        );
    }

    /// Over-capacity with a tempered fixture draw solves the coupled TMV and
    /// heat-exchanger equilibrium: the burner delivers exactly `Q_max`, and
    /// the reconstructed hot-side flow carries it. The cases straddle the
    /// `q_at_fix_w` boundary (where the valve first needs no cold dilution),
    /// including the boundary point itself, whose outlet is the fixture
    /// target.
    #[test]
    fn over_capacity_solves_the_coupled_tmv_and_heat_exchanger_equilibrium() {
        let env = env_with_mains(20.0);
        let q_at_fix_w = (0.1 + 0.02) * CP_LIQUID_WATER_J_KG_K * (40.6 - 20.0);
        for (q_max, expected_outlet_c) in
            [(10_000.0, 39.9362), (q_at_fix_w, 40.6), (10_600.0, 43.7943)]
        {
            let cfg = tankless_for_test(50.0, 0.1, q_max, None, Some(0.02));
            let mut eq = TanklessWH::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
            assert!(
                (thermal_w - q_max).abs() < 1e-6,
                "Q_max {q_max}: thermal output must saturate at capacity, got {thermal_w}"
            );
            assert!(
                (outlet_c - expected_outlet_c).abs() < 1e-3,
                "Q_max {q_max}: outlet must be {expected_outlet_c} C, got {outlet_c}"
            );
            // The reconstructed hot-side flow must carry exactly Q_max.
            let hot_fraction = super::tmv_hot_fraction(40.6, outlet_c, 20.0);
            let m_hot_kg_s = 0.1 * hot_fraction + 0.02;
            let reconstructed_w = m_hot_kg_s * CP_LIQUID_WATER_J_KG_K * (outlet_c - 20.0);
            assert!(
                (reconstructed_w - q_max).abs() < 1e-6 * q_max,
                "Q_max {q_max}: reconstructed heat {reconstructed_w} must equal capacity"
            );
        }
    }

    /// A 0.04 kg/s mixed draw whose tempered hot fraction (about 0.0275 kg/s)
    /// falls below the 0.03 kg/s ignition threshold stays off and passes water
    /// through at inlet temperature.
    #[test]
    fn tempered_low_flow_below_the_ignition_threshold_stays_off() {
        let env = env_with_mains(20.0);
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(0.04);
        typed.min_flow_kg_s = Some(0.03);
        let cfg = config_from_typed(typed);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
        assert_eq!(thermal_w, 0.0);
        assert_eq!(
            outlet_c, 20.0,
            "a non-firing unit passes water through at inlet"
        );
    }

    /// When the mains already meets the fixture target the tempered hot
    /// fraction is zero: a fixture-only draw cannot fire, while an appliance
    /// draw alone still heats to setpoint.
    #[test]
    fn warm_mains_leaves_only_the_appliance_draw_to_heat() {
        let env = env_with_mains(45.0);
        let fixture_only = tankless_for_test(50.0, 0.1, 30_000.0, None, None);
        let mut eq = TanklessWH::new(fixture_only.clone());
        eq.init(&fixture_only, &env).unwrap();
        let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
        assert_eq!(
            thermal_w, 0.0,
            "a fixture-only draw above the target cannot fire"
        );
        assert_eq!(outlet_c, 45.0);

        let combined = tankless_for_test(50.0, 0.1, 30_000.0, None, Some(0.02));
        let mut eq = TanklessWH::new(combined.clone());
        eq.init(&combined, &env).unwrap();
        let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
        let expected = 0.02 * CP_LIQUID_WATER_J_KG_K * (50.0 - 45.0);
        assert!((thermal_w - expected).abs() < 1e-6);
        assert!((outlet_c - 50.0).abs() < 1e-6);

        // Capacity saturation uses that same appliance-only hot flow. The
        // fixture draw must not re-enter the denominator when mains is warm.
        let limited = tankless_for_test(50.0, 0.1, 100.0, None, Some(0.02));
        let mut eq = TanklessWH::new(limited.clone());
        eq.init(&limited, &env).unwrap();
        let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
        assert_eq!(thermal_w, 100.0);
        let expected_outlet_c = 45.0 + 100.0 / (0.02 * CP_LIQUID_WATER_J_KG_K);
        assert!((outlet_c - expected_outlet_c).abs() < 1e-12);
    }

    /// A power outage holds the water heater at the 2 C freeze-protection
    /// setpoint, below the inlet, so no heat is added.
    #[test]
    fn freeze_protection_setpoint_below_inlet_adds_no_heat() {
        let mut env = env_with_mains(20.0);
        env.unavailable_periods.power_outage = true;
        let cfg = tankless_for_test(50.0, 0.2, 30_000.0, None, None);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
        assert_eq!(thermal_w, 0.0);
        assert_eq!(outlet_c, 20.0);
    }

    /// Zero duty and zero capacity are both non-firing branches that return
    /// `(0.0, inlet_temp_c)`.
    #[test]
    fn zero_duty_and_zero_capacity_add_no_heat() {
        use hares_types::ControlSignal;
        let env = env_with_mains(20.0);

        let zero_capacity = tankless_for_test(50.0, 0.2, 0.0, None, None);
        let mut eq = TanklessWH::new(zero_capacity.clone());
        eq.init(&zero_capacity, &env).unwrap();
        let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
        assert_eq!(thermal_w, 0.0);
        assert_eq!(outlet_c, 20.0);

        let cfg = tankless_for_test(50.0, 0.2, 30_000.0, None, None);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        })
        .unwrap();
        let (thermal_w, outlet_c) = stepped_output(&mut eq, &env);
        assert_eq!(thermal_w, 0.0);
        assert_eq!(outlet_c, 20.0);
    }

    #[test]
    fn fuel_input_overflow_fails_before_tracker_or_port_mutation() {
        use hares_types::ControlSignal;

        let mut typed = typed_config();
        typed.energy_factor = Some(1e-6);
        typed.heating_capacity_w = Some(f64::MAX);
        typed.draw_flow_rate_kg_s = Some(1.0);
        let cfg = config_from_typed(typed);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 1e300 })
            .unwrap();
        let before = eq.save_state().unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());

        let err = eq
            .step(&env(), Duration::from_secs(60), &mut ports)
            .expect_err("a finite draw and hot-side demand can still overflow fuel input");

        assert!(
            err.to_string().contains("fuel input"),
            "the error names the overflowing derived value: {err}"
        );
        assert_eq!(eq.save_state().unwrap(), before);
        assert_eq!(eq.draw_tracker.current_hour_volume_l, 0.0);
        assert_eq!(ports.fuel.get(FuelType::Gas), 0.0);
    }

    /// A custom fixture delivery temperature drives the tempered load, and an
    /// invalid value fails closed naming the field.
    #[test]
    fn fixture_delivery_temp_c_override_drives_the_load_and_validates() {
        let env = env_with_mains(20.0);
        let cfg = tankless_for_test(50.0, 0.1, 30_000.0, Some(45.0), None);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let (thermal_w, _) = stepped_output(&mut eq, &env);
        let expected = 0.1 * CP_LIQUID_WATER_J_KG_K * (45.0 - 20.0);
        assert!((thermal_w - expected).abs() < 1e-6);

        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut typed = typed_config();
            typed.fixture_delivery_temp_c = Some(bad);
            let err = typed
                .validate()
                .expect_err("an invalid fixture delivery temperature must fail closed");
            assert!(
                err.to_string()
                    .contains("tankless_wh: fixture_delivery_temp_c"),
                "the error names the field for {bad}: {err}"
            );
        }
    }

    /// The steady-state step performs zero heap allocations: the tempering
    /// arithmetic and the closed-form over-capacity solve are pure.
    #[test]
    fn steady_state_step_performs_no_heap_allocations() {
        let mut typed = typed_config();
        typed.draw_flow_rate_kg_s = Some(1.0);
        typed.heating_capacity_w = Some(20_000.0);
        let cfg = config_from_typed(typed);
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        let env = env();
        // The first step fills the telemetry slot caches and the port maps.
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the crate's test build installs the counting allocator");
        for _ in 0..4 {
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the crate's test build installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "TanklessWH::step allocated {} times in steady state",
            after - before
        );
    }

    /// A checkpoint round trip restores the exact per-step state: the next
    /// step from the restored unit matches the original bit for bit.
    #[test]
    fn checkpoint_round_trip_preserves_the_next_step_bitwise() {
        assert_eq!(
            <TanklessWH as Equipment>::checkpoint_version(),
            4,
            "the tankless checkpoint format version carries the runtime usage multiplier"
        );
        let cfg = config();
        let mut eq = TanklessWH::new(cfg.clone());
        eq.init(&cfg, &env()).unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env(), Duration::from_secs(60), &mut ports)
            .unwrap();

        let saved = eq.save_state().unwrap();
        let mut restored = TanklessWH::new(cfg.clone());
        restored.init(&cfg, &env()).unwrap();
        restored.load_state(&saved).unwrap();

        let mut original_ports = PortSlots::from_declarations(eq.ports());
        let mut restored_ports = PortSlots::from_declarations(restored.ports());
        eq.step(&env(), Duration::from_secs(60), &mut original_ports)
            .unwrap();
        restored
            .step(&env(), Duration::from_secs(60), &mut restored_ports)
            .unwrap();

        for key in [
            tk::OUTLET_TEMP_C,
            tk::THERMAL_OUTPUT_W,
            tk::FUEL_INPUT_W,
            tk::DRAW_FLOW_RATE_KG_S,
        ] {
            let original = eq.telemetry().get(key).unwrap();
            let round_tripped = restored.telemetry().get(key).unwrap();
            assert_eq!(
                original.to_bits(),
                round_tripped.to_bits(),
                "{key} must be bit-identical after a checkpoint round trip"
            );
        }
    }
}
