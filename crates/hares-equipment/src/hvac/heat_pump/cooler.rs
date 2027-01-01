//! Heat-pump cooler variants.

use std::borrow::Cow;
use std::time::Duration;

use hares_physics::ground::SourceTemperature;
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, EndUse,
    EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError,
    HvacControllerUpdate, OperatingMode, PortContribution, PortDeclaration, PortSlots,
    ResolvedHvacController, Telemetry,
};

use crate::{Equipment, EquipmentConfig, ThermostatSetpointState};

use super::super::ac_config::{CentralAirConditionerConfig, HeatPumpCoolerConfig};
use super::super::air_conditioner::AirConditioner;
use super::super::core_config::require_typed_with_source_context;
use super::super::crankcase::{
    ASHP_CRANKCASE_HEATER_THRESHOLD_C, MSHP_CRANKCASE_HEATER_THRESHOLD_C,
};
use super::super::helpers::resolve_served_zone;
use crate::config::constructor_equipment_id;

/// Applies preserved continuity to a cooler wrapper's inner air conditioner,
/// resets the wrapper's own stale nominal draw, and republishes the wrapper's
/// folded immediate core output.
fn apply_continuity_to_cooler_wrapper(
    inner: &mut AirConditioner,
    descriptor: &EquipmentDescriptor,
    core_output: &mut CoreOutput,
    last_nominal_draw_w: &mut Option<f64>,
    state: &crate::EquipmentContinuityState,
) -> crate::Result<()> {
    inner.apply_continuity_state(state)?;
    *last_nominal_draw_w = None;
    super::super::continuity::publish_continuity_core_output(
        descriptor,
        core_output,
        Some(inner.core.hvac.effective_setpoints().cooling_c),
    );
    Ok(())
}

pub struct HpCooler {
    inner: AirConditioner,
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    is_mshp: bool,
    compressor_pair_id: Option<String>,
}

impl HpCooler {
    fn build(config: EquipmentConfig, equipment_type: &'static str, is_mshp: bool) -> Self {
        let mut inner = AirConditioner::new(config.clone());
        if is_mshp {
            let mshp_type = crate::hvac::hvac_core::HvacEquipmentType::MiniSplitCool;
            inner.core.hvac.config.equipment_type = mshp_type;
            inner.core.hvac.config.airflow_m3_s_per_w = mshp_type.default_airflow_m3_s_per_w();
        } else {
            let ashp_cool_type = crate::hvac::hvac_core::HvacEquipmentType::AshpHeatPumpCooling;
            inner.core.hvac.config.equipment_type = ashp_cool_type;
            inner.core.hvac.config.airflow_m3_s_per_w = ashp_cool_type.default_airflow_m3_s_per_w();
        }
        // A directly constructed cooler owns no crankcase heater until its
        // config supplies explicit watts: the paired heater is the sole owner.
        inner.core.crankcase_rated_w = 0.0;
        inner.core.crankcase_threshold_c = f64::NEG_INFINITY;
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::HVAC_COOLING,
                equipment_type: Cow::Borrowed(equipment_type),
                zone: inner.descriptor().zone,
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
                telemetry_fields: inner.descriptor().telemetry_fields.clone(),
                zone_type: None,
            },
            ports: inner.ports().to_vec(),
            inner,
            is_mshp,
            compressor_pair_id: None,
        }
    }

    #[must_use]
    pub fn ashp_cooler(config: EquipmentConfig) -> Self {
        Self::build(config, "ASHP Cooler", false)
    }

    #[must_use]
    pub fn mshp_cooler(config: EquipmentConfig) -> Self {
        Self::build(config, "MSHP Cooler", true)
    }

    fn typed_hp_to_central_ac_config(
        source: &EquipmentConfig,
        hp_cfg: &HeatPumpCoolerConfig,
        is_mshp: bool,
    ) -> crate::Result<EquipmentConfig> {
        let is_mini_split = is_mshp || hp_cfg.common.is_mini_split;
        let eir = hp_cfg
            .common
            .cooling_eir
            .or_else(|| {
                hp_cfg
                    .common
                    .stage_cooling_eirs
                    .as_ref()
                    .and_then(|eirs| eirs.last().copied())
            })
            .ok_or_else(|| {
                HaresError::Equipment(
                    "HeatPumpCoolerConfig requires cooling_eir or stage_cooling_eirs".to_string(),
                )
            })?;

        let capacity_w = hp_cfg
            .common
            .cooling_capacity_w
            .or_else(|| {
                hp_cfg
                    .common
                    .stage_cooling_capacities_w
                    .as_ref()
                    .and_then(|caps| caps.last().copied())
            })
            .unwrap_or(8_000.0);

        let mapped = CentralAirConditionerConfig {
            equipment_id: hp_cfg.common.equipment_id,
            zone_id: hp_cfg.common.zone_id,
            capacity_w,
            eir,
            shr: hp_cfg.common.shr,
            number_of_speeds: hp_cfg.effective_number_of_speeds(),
            speed_control_mode: hp_cfg.common.speed_control_mode,
            stage_capacities_w: hp_cfg.common.stage_cooling_capacities_w.clone(),
            stage_eirs: hp_cfg.common.stage_cooling_eirs.clone(),
            stage_shrs: hp_cfg.stage_shrs.clone(),
            fan_power_w: hp_cfg.common.fan_power_w,
            fan_power_w_per_cfm: hp_cfg.common.fan_power_w_per_cfm,
            setpoint: hp_cfg.common.setpoint.clone(),
            hysteresis_c: hp_cfg.common.hysteresis_c,
            airflow_m3_s_per_w: hp_cfg.common.airflow_m3_s_per_w,
            design_airflow_m3_s: hp_cfg.common.design_airflow_m3_s,
            fraction_load_served: hp_cfg.common.fraction_cooling_load_served,
            crankcase_heater_w: Some(hp_cfg.crankcase_heater_w.unwrap_or(0.0)),
            crankcase_heater_threshold_c: Some(hp_cfg.crankcase_heater_threshold_c.unwrap_or(
                if is_mini_split {
                    MSHP_CRANKCASE_HEATER_THRESHOLD_C
                } else {
                    ASHP_CRANKCASE_HEATER_THRESHOLD_C
                },
            )),
            crankcase_capacity_curve_coeffs: hp_cfg.crankcase_capacity_curve_coeffs,
            duct: hp_cfg.common.duct.clone(),
            system_type: is_mini_split.then(|| "mini-split".to_string()),
            startup_cd: None,
            plf_cd: hp_cfg.common.plf_cd,
            biquadratic_x1_min: hp_cfg.common.biquadratic_x1_min,
            biquadratic_x1_max: hp_cfg.common.biquadratic_x1_max,
            biquadratic_x2_min: hp_cfg.common.biquadratic_x2_min,
            biquadratic_x2_max: hp_cfg.common.biquadratic_x2_max,
            ff_min: hp_cfg.common.ff_min,
            ff_max: hp_cfg.common.ff_max,
            plf_min: hp_cfg.common.plf_min,
            plf_max: hp_cfg.common.plf_max,
            capacity_biquadratic_coeffs: hp_cfg.common.capacity_biquadratic_coeffs.clone(),
            eir_biquadratic_coeffs: hp_cfg.common.eir_biquadratic_coeffs.clone(),
            eir_plr_coefficients: hp_cfg.common.eir_plr_coefficients.clone(),
            cap_ff_coeffs: hp_cfg.common.cap_ff_coeffs.clone(),
            eir_ff_coeffs: hp_cfg.common.eir_ff_coeffs.clone(),
            curves: hp_cfg.common.curves.clone(),
            secondary_pf: hp_cfg.common.secondary_pf.and_then(|pf| pf.fan_only()),
            charge_defect_ratio: hp_cfg.common.charge_defect_ratio,
            // The heat-pump cooler's economizer surface rides its own row;
            // the central-AC mapping carries none today.
            economizer: None,
            // Minimum OAT for cooling compressor operation [°C].
            // Below this temperature the compressor is locked out so that an
            // economizer can provide free cooling. Default 10.0 °C per ASHRAE
            // 90.1-2022 §6.5.1.4 economizer changeover guidance.
            // EnergyPlus `UnitarySystem.cc:12778`: `OutsideDryBulbTemp > m_MinOATCompressorCooling`.
            min_oat_compressor_cooling_c: Some(hp_cfg.min_oat_cooling_c),
        };

        let mut cfg = EquipmentConfig::from_typed(
            source.name.clone(),
            "Air Conditioner".to_string(),
            mapped,
        )?;
        // Propagate the instance ZIP/power-factor sidecar so overrides on the
        // original HP cooler config (e.g. a pf-0 sentinel for Rule R1 twin
        // tests, or a user "zip" override) reach the inner AirConditioner that
        // resolves its ZIP through the mapped "Air Conditioner" config.
        cfg.zip = source.zip;
        cfg.zone_map = source.zone_map.clone();
        cfg.zone_capacitance_j_per_k = source.zone_capacitance_j_per_k;
        cfg.electrical_bus_id = source.electrical_bus_id;
        cfg.hvac_sequence_rank = source.hvac_sequence_rank;
        cfg.hvac_is_backup = source.hvac_is_backup;
        cfg.source_system_id = source.source_system_id.clone();
        cfg.distribution_system_idref = source.distribution_system_idref.clone();
        cfg.hvac_controller = source.hvac_controller;
        Ok(cfg)
    }
}

impl Equipment for HpCooler {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.inner.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, time_res_s: i64) -> Option<bool> {
        self.inner.hvac_load_to_setpoint(time_res_s)
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        self.inner.validate_signal(signal)
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        self.inner.hvac_controller()
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        self.inner.prepare_hvac_controller_update(update)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        self.inner.apply_hvac_controller(update)
    }

    fn supports_duct_sealing(&self) -> bool {
        self.inner.supports_duct_sealing()
    }

    fn duct_distribution(&self) -> Option<hares_types::ResolvedDuctDistribution> {
        self.inner.duct_distribution()
    }

    fn prepare_duct_sealing_update(
        &self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<hares_types::ResolvedDuctDistribution> {
        self.inner.prepare_duct_sealing_update(update)
    }

    fn apply_duct_sealing(
        &mut self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<bool> {
        let changed = self.inner.apply_duct_sealing(update)?;
        if changed {
            self.ports = self.inner.ports().to_vec();
        }
        Ok(changed)
    }

    fn compressor_pair_id(&self) -> Option<&str> {
        self.compressor_pair_id.as_deref()
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        self.inner.shared_design_airflow_m3_s()
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.inner.set_shared_design_airflow_m3_s(airflow_m3_s);
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        self.inner.shared_airflow_info()
    }

    fn last_compressor_rtf(&self) -> f64 {
        self.inner.last_cooling_rtf()
    }

    fn cooling_min_oat_c(&self) -> Option<f64> {
        Some(self.inner.cooling_min_oat_c())
    }

    fn hvac_sequence_rank(&self) -> Option<u32> {
        self.inner.hvac_sequence_rank()
    }

    fn hvac_is_backup(&self) -> bool {
        self.inner.hvac_is_backup()
    }

    fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.inner.set_sequential_allocation_mode(enabled);
    }

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.inner.set_duct_step_context(ctx);
    }

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.inner.core.reset_stochastic_state();
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        self.inner.schedule_column_indices()
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        self.inner.remap_schedule_columns(remaps)
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.inner.prepare_control(env)
    }

    fn descriptor(&self) -> &hares_types::EquipmentDescriptor {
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
        let mut typed_hp_cfg =
            require_typed_with_source_context::<HeatPumpCoolerConfig>(config, "Heat Pump Cooler")?;
        // The constructor class is authoritative for mini-split semantics: a
        // class-constructed MSHP cooler may carry a typed config whose
        // `is_mini_split` is still at its serde default of false. Normalize it
        // before validation and mapping so validation, speed derivation, stage
        // tables and SHRs, and the generated fallback share one predicate.
        if self.is_mshp {
            typed_hp_cfg.common.is_mini_split = true;
        }
        resolve_served_zone(config, self.descriptor.zone)?;
        typed_hp_cfg.validate()?;
        // An air-source or mini-split heat pump has no circulation pump: a
        // `pump` override fails closed rather than being silently dropped.
        if let Some(pf) = &typed_hp_cfg.common.secondary_pf
            && pf.pump.is_some()
        {
            return Err(HaresError::Equipment(format!(
                "{}: secondary_pf.pump is not applicable; an air-source or mini-split \
                 heat pump has no circulation pump",
                config.name
            )));
        }
        let mapped = Self::typed_hp_to_central_ac_config(config, &typed_hp_cfg, self.is_mshp)?;
        self.inner.init(&mapped, env)?;
        self.compressor_pair_id = typed_hp_cfg.common.compressor_pair_id.clone();
        self.descriptor.zone = self.inner.descriptor().zone;
        self.ports = self.inner.ports().to_vec();
        let n_speeds = self.inner.core.hvac.config.cooling_capacities_w.len();
        if let Some(shrs) = &typed_hp_cfg.stage_shrs {
            if !shrs.is_empty() && shrs.len() != n_speeds {
                return Err(HaresError::Equipment(format!(
                    "stage_shrs length {} does not match speed stage count {}",
                    shrs.len(),
                    n_speeds
                )));
            }
            self.inner.core.stage_shrs = shrs.clone();
        }

        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.inner.update_control(env)
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.inner.core.step(env, dt, ports)
    }

    fn telemetry(&self) -> &Telemetry {
        self.inner.telemetry()
    }

    fn core_output(&self) -> &CoreOutput {
        self.inner.core_output()
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        self.inner.thermostat_band_class()
    }

    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        self.inner.thermostat_axes()
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        self.inner.thermostat_setpoint_state()
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        // Primary component: the compressor ZIP resolved by the inner
        // AirConditioner (the user "zip" sidecar is propagated to it).
        self.inner.resolved_zip()
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        // No electric component beyond the inner unit's: its assembled
        // nominal draw is this cooler's.
        self.inner.nominal_electric_draw_w()
    }

    fn checkpoint_version() -> u32 {
        <AirConditioner as Equipment>::checkpoint_version()
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        self.inner.save_state()
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        self.inner.save_rollback_state()
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        let status = self.inner.rollback_state(state);
        if !matches!(status, crate::ComponentRollback::Corrupted(_)) {
            self.ports = self.inner.ports().to_vec();
        }
        status
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        self.inner.load_state(state)?;
        self.ports = self.inner.ports().to_vec();
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        self.inner.apply_signal(signal)
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        self.inner.ideal_target()
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        self.inner.preview_hvac_call(env)
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        self.inner
            .ideal_capacity_has_delivery(env, target_c, solved_capacity_w)
    }

    fn refresh_ideal_capacity_staging(&mut self, env: &EnvironmentState) {
        self.inner.refresh_ideal_capacity_staging(env);
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        self.inner.resolved_parameters()
    }

    fn take_health_counts(&mut self) -> hares_types::EquipmentHealthCounts {
        self.inner.take_health_counts()
    }

    fn drain_warnings(&mut self, out: &mut Vec<hares_types::Warning>) {
        self.inner.drain_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        self.inner.capture_continuity_state()
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        self.inner.apply_continuity_state(state)
    }
}

// ---------------------------------------------------------------------------
// Ground-source heat pump cooler
// ---------------------------------------------------------------------------

pub struct GshpCooler {
    inner: AirConditioner,
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    core_output: CoreOutput,
    pump_loop_depth_m: f64,
    pump_pipe_diameter_m: f64,
    pump_flow_rate_m3_per_s: f64,
    pump_efficiency: f64,
    pump_motor_efficiency: f64,
    pump_system_head_loss_m: f64,
    /// The ground-loop pump motor component (pf 0.84,
    /// `hvac::reactive::LOOP_PUMP_ZIP`), honouring the unit-level pf=0
    /// sentinel: its real polynomial scales the pump's draw at the bus
    /// voltage through the recorded deep-sag form, and its reactive side
    /// drives Q (the reactive sum's surface: the unit-level pf = 0.0
    /// sentinel included; the pump's REAL response never consults this
    /// row). The compressor/fan/crankcase
    /// response comes from the inner [`AirConditioner`].
    pump_zip: hares_physics::zip::ZipLoad,
    /// Memo of `pump_zip.pf`'s tangent, refreshed when `pump_zip` is
    /// (re)assigned.
    pump_zip_pf_cache: hares_physics::zip::PowerFactorCache,
    /// The moment's nominal component draw of the most recent step (the
    /// inner unit's assembled nominal plus the pump's pre-scaling draw):
    /// the premise aggregate's weight for this unit, which un-scales the
    /// stepped draw through the assembled response it reports. `None` when
    /// the step drew nothing.
    last_nominal_draw_w: Option<f64>,
    compressor_pair_id: Option<String>,
}

impl GshpCooler {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let mut inner = AirConditioner::new(config.clone());
        let gshp_type = crate::hvac::hvac_core::HvacEquipmentType::GshpHeatPumpCooling;
        inner.core.hvac.config.equipment_type = gshp_type;
        inner.core.hvac.config.airflow_m3_s_per_w = gshp_type.default_airflow_m3_s_per_w();
        // GSHP: compressor is indoors; no crankcase heater is modeled.
        inner.core.crankcase_rated_w = 0.0;
        inner.core.crankcase_threshold_c = f64::NEG_INFINITY;
        // Source temperature: use transient borehole g-function model.
        // Default borehole config: 60 m depth, 2.0 W/m·K soil, 0.05 m²/day diffusivity.
        inner.core.source_temp = SourceTemperature::BoreholeGFunction {
            model: std::sync::Arc::new(hares_physics::borehole::BoreholeGFunctionModel::new(
                hares_physics::borehole::BoreholeConfig::default(),
            )),
        };
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::HVAC_COOLING,
                equipment_type: Cow::Borrowed("GSHP Cooler"),
                zone: inner.descriptor().zone,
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
                telemetry_fields: inner.descriptor().telemetry_fields.clone(),
                zone_type: None,
            },
            ports: inner.ports().to_vec(),
            inner,
            core_output: CoreOutput::default(),
            pump_loop_depth_m: 60.0,
            pump_pipe_diameter_m: 0.025,
            pump_flow_rate_m3_per_s: 0.00019,
            pump_efficiency: 0.35,
            pump_motor_efficiency: 0.40,
            pump_system_head_loss_m: 3.0,
            pump_zip: hares_physics::zip::ZipLoad::constant_power(),
            pump_zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            last_nominal_draw_w: None,
            compressor_pair_id: None,
        }
    }

    fn typed_gshp_to_central_ac_config(
        source: &EquipmentConfig,
        hp_cfg: &HeatPumpCoolerConfig,
    ) -> crate::Result<EquipmentConfig> {
        let eir = hp_cfg
            .common
            .cooling_eir
            .or_else(|| {
                hp_cfg
                    .common
                    .stage_cooling_eirs
                    .as_ref()
                    .and_then(|eirs| eirs.last().copied())
            })
            .ok_or_else(|| {
                HaresError::Equipment(
                    "HeatPumpCoolerConfig requires cooling_eir or stage_cooling_eirs".to_string(),
                )
            })?;

        let capacity_w = hp_cfg
            .common
            .cooling_capacity_w
            .or_else(|| {
                hp_cfg
                    .common
                    .stage_cooling_capacities_w
                    .as_ref()
                    .and_then(|caps| caps.last().copied())
            })
            .unwrap_or(8_000.0);

        let mapped = CentralAirConditionerConfig {
            equipment_id: hp_cfg.common.equipment_id,
            zone_id: hp_cfg.common.zone_id,
            capacity_w,
            eir,
            shr: hp_cfg.common.shr,
            number_of_speeds: hp_cfg.effective_number_of_speeds(),
            speed_control_mode: hp_cfg.common.speed_control_mode,
            stage_capacities_w: hp_cfg.common.stage_cooling_capacities_w.clone(),
            stage_eirs: hp_cfg.common.stage_cooling_eirs.clone(),
            stage_shrs: hp_cfg.stage_shrs.clone(),
            fan_power_w: hp_cfg.common.fan_power_w,
            fan_power_w_per_cfm: hp_cfg.common.fan_power_w_per_cfm,
            setpoint: hp_cfg.common.setpoint.clone(),
            hysteresis_c: hp_cfg.common.hysteresis_c,
            airflow_m3_s_per_w: hp_cfg.common.airflow_m3_s_per_w,
            design_airflow_m3_s: hp_cfg.common.design_airflow_m3_s,
            fraction_load_served: hp_cfg.common.fraction_cooling_load_served,
            // Ground-source coolers have no crankcase heater; the explicit
            // zero keeps the mapped central-AC default out of the unit.
            crankcase_heater_w: Some(0.0),
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: hp_cfg.common.duct.clone(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: hp_cfg.common.biquadratic_x1_min,
            biquadratic_x1_max: hp_cfg.common.biquadratic_x1_max,
            biquadratic_x2_min: hp_cfg.common.biquadratic_x2_min,
            biquadratic_x2_max: hp_cfg.common.biquadratic_x2_max,
            ff_min: hp_cfg.common.ff_min,
            ff_max: hp_cfg.common.ff_max,
            plf_min: hp_cfg.common.plf_min,
            plf_max: hp_cfg.common.plf_max,
            capacity_biquadratic_coeffs: hp_cfg.common.capacity_biquadratic_coeffs.clone(),
            eir_biquadratic_coeffs: hp_cfg.common.eir_biquadratic_coeffs.clone(),
            eir_plr_coefficients: hp_cfg.common.eir_plr_coefficients.clone(),
            cap_ff_coeffs: hp_cfg.common.cap_ff_coeffs.clone(),
            eir_ff_coeffs: hp_cfg.common.eir_ff_coeffs.clone(),
            curves: hp_cfg.common.curves.clone(),
            secondary_pf: hp_cfg.common.secondary_pf.and_then(|pf| pf.fan_only()),
            charge_defect_ratio: hp_cfg.common.charge_defect_ratio,
            plf_cd: hp_cfg.common.plf_cd,
            // GSHP: compressor is indoors on a ground loop; OAT lockout does not apply.
            min_oat_compressor_cooling_c: None,
            economizer: None,
        };

        let mut cfg = EquipmentConfig::from_typed(
            source.name.clone(),
            "Air Conditioner".to_string(),
            mapped,
        )?;
        // Propagate the instance ZIP/power-factor sidecar so overrides on the
        // original HP cooler config (e.g. a pf-0 sentinel for Rule R1 twin
        // tests, or a user "zip" override) reach the inner AirConditioner that
        // resolves its ZIP through the mapped "Air Conditioner" config.
        cfg.zip = source.zip;
        cfg.zone_map = source.zone_map.clone();
        cfg.zone_capacitance_j_per_k = source.zone_capacitance_j_per_k;
        cfg.electrical_bus_id = source.electrical_bus_id;
        cfg.hvac_sequence_rank = source.hvac_sequence_rank;
        cfg.hvac_is_backup = source.hvac_is_backup;
        cfg.source_system_id = source.source_system_id.clone();
        cfg.distribution_system_idref = source.distribution_system_idref.clone();
        cfg.hvac_controller = source.hvac_controller;
        Ok(cfg)
    }
}

impl Equipment for GshpCooler {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        self.inner.shared_design_airflow_m3_s()
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.inner.set_shared_design_airflow_m3_s(airflow_m3_s);
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        self.inner.shared_airflow_info()
    }

    fn compressor_pair_id(&self) -> Option<&str> {
        self.compressor_pair_id.as_deref()
    }

    fn cooling_min_oat_c(&self) -> Option<f64> {
        Some(self.inner.cooling_min_oat_c())
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.inner.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, time_res_s: i64) -> Option<bool> {
        self.inner.hvac_load_to_setpoint(time_res_s)
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        self.inner.validate_signal(signal)
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        self.inner.hvac_controller()
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        self.inner.prepare_hvac_controller_update(update)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        self.inner.apply_hvac_controller(update)
    }

    fn supports_duct_sealing(&self) -> bool {
        self.inner.supports_duct_sealing()
    }

    fn duct_distribution(&self) -> Option<hares_types::ResolvedDuctDistribution> {
        self.inner.duct_distribution()
    }

    fn prepare_duct_sealing_update(
        &self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<hares_types::ResolvedDuctDistribution> {
        self.inner.prepare_duct_sealing_update(update)
    }

    fn apply_duct_sealing(
        &mut self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<bool> {
        let changed = self.inner.apply_duct_sealing(update)?;
        if changed {
            self.ports = self.inner.ports().to_vec();
        }
        Ok(changed)
    }

    fn hvac_sequence_rank(&self) -> Option<u32> {
        self.inner.hvac_sequence_rank()
    }

    fn hvac_is_backup(&self) -> bool {
        self.inner.hvac_is_backup()
    }

    fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.inner.set_sequential_allocation_mode(enabled);
    }

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.inner.set_duct_step_context(ctx);
    }

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.inner.core.reset_stochastic_state();
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        self.inner.schedule_column_indices()
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        self.inner.remap_schedule_columns(remaps)
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.inner.prepare_control(env)
    }

    fn descriptor(&self) -> &hares_types::EquipmentDescriptor {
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
        let typed_hp_cfg =
            require_typed_with_source_context::<HeatPumpCoolerConfig>(config, "GSHP Cooler")?;
        resolve_served_zone(config, self.descriptor.zone)?;
        typed_hp_cfg.validate()?;
        if let Some(w) = typed_hp_cfg.crankcase_heater_w
            && w > 0.0
        {
            return Err(HaresError::Equipment(format!(
                "{}: crankcase_heater_w={w} is not applicable; a ground-source heat pump \
                 has no crankcase heater",
                config.name
            )));
        }
        let mapped = Self::typed_gshp_to_central_ac_config(config, &typed_hp_cfg)?;
        self.inner.init(&mapped, env)?;
        self.compressor_pair_id = typed_hp_cfg.common.compressor_pair_id.clone();
        self.descriptor.zone = self.inner.descriptor().zone;
        self.ports = self.inner.ports().to_vec();
        // GSHP: compressor is indoors; keep the crankcase heater disabled
        // after the inner air-conditioner initialization.
        self.inner.core.crankcase_rated_w = 0.0;
        self.inner.core.crankcase_threshold_c = f64::NEG_INFINITY;

        // Ground-loop circulation pump parameters from typed config.
        self.pump_loop_depth_m = typed_hp_cfg
            .common
            .pump_loop_depth_m
            .unwrap_or(self.pump_loop_depth_m);
        self.pump_pipe_diameter_m = typed_hp_cfg
            .common
            .pump_pipe_diameter_m
            .unwrap_or(self.pump_pipe_diameter_m);
        self.pump_flow_rate_m3_per_s = typed_hp_cfg
            .common
            .pump_flow_rate_m3_per_s
            .unwrap_or(self.pump_flow_rate_m3_per_s);
        self.pump_efficiency = typed_hp_cfg
            .common
            .pump_efficiency
            .unwrap_or(self.pump_efficiency);
        self.pump_motor_efficiency = typed_hp_cfg
            .common
            .pump_motor_efficiency
            .unwrap_or(self.pump_motor_efficiency);
        self.pump_system_head_loss_m = typed_hp_cfg
            .common
            .pump_system_head_loss_m
            .unwrap_or(self.pump_system_head_loss_m);

        // The ground model takes the borehole geometry the typed config
        // declares; the shared mapping also feeds its validation. This
        // replaces the default BoreholeGFunctionModel constructed in new().
        self.inner.core.source_temp = SourceTemperature::BoreholeGFunction {
            model: std::sync::Arc::new(hares_physics::borehole::BoreholeGFunctionModel::new(
                typed_hp_cfg.common.borehole_config(),
            )),
        };

        let resolved = crate::config::resolve_reactive_zip(config)?;
        self.pump_zip = crate::hvac::reactive::secondary_motor_zip(
            &resolved,
            crate::hvac::reactive::secondary_motor_zip_with_pf(
                crate::hvac::reactive::LOOP_PUMP_ZIP,
                typed_hp_cfg.common.secondary_pf.and_then(|pf| pf.pump),
            ),
        );
        self.pump_zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.pump_zip.pf);
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.inner.update_control(env)
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.inner.step(env, dt, ports)?;

        // Record borehole heat exchange for transient ground model.
        // Cooling mode: heat is rejected TO the ground (positive Q in
        // Eskilson's convention). Q_condenser = cooling_output + compressor_power.
        let dt_s = dt.as_secs_f64();
        let (coil_sens_w, coil_lat_w) = self.inner.coil_cooling_w();
        // The borehole balance is the heat the condenser rejects: the served
        // coil cooling plus the served compressor draw. Both are already
        // served (bus-availability scaled). The declared load fraction no
        // longer scales the served surface; a zero fraction is held in
        // `Standby` by the inner control pass, so the compressor never runs.
        let served_compressor_w = self.inner.core.last_compressor_w;
        let borehole_heat_w = coil_sens_w + coil_lat_w + served_compressor_w;
        self.inner
            .core
            .source_temp
            .record_source_heat_rate(borehole_heat_w, dt_s);

        // Ground-loop circulation pump: runs whenever the GSHP compressor is
        // active. `last_cooling_rtf > 0` means the compressor was on this step.
        let compressor_ran = self.inner.core.last_cooling_rtf > 0.0;
        let pump_nominal_w = if compressor_ran {
            hares_physics::pump::compute_ground_loop_pump_power_w(
                self.pump_loop_depth_m,
                self.pump_pipe_diameter_m,
                self.pump_flow_rate_m3_per_s,
                self.pump_efficiency,
                self.pump_motor_efficiency,
                self.pump_system_head_loss_m,
            )
        } else {
            0.0
        };
        let pump_w = if compressor_ran {
            pump_nominal_w
            // The declared deep-sag response (docs/PHYSICS_DECISIONS.md,
            // the deep-sag entry): the pump motor's draw evaluates its
            // pump-motor row at the ACTUAL bus voltage (the physical row,
            // the sentinel or not: pf = 0.0 is reactive-only). The inner
            // AirConditioner carries the compressor/fan response.
            * crate::hvac::reactive::secondary_motor_real_multiplier(
                &crate::hvac::reactive::LOOP_PUMP_ZIP,
                env.grid.bus_voltage_pu(self.electrical_bus_id()),
            )
        } else {
            0.0
        };
        // The moment's nominal component draw: the inner unit's assembled
        // nominal (its components' pre-scaling sum) plus the pump's
        // pre-scaling draw. The premise aggregate weights this unit by it
        // and answers the assembled response, the combined scaled draw
        // over it.
        let nominal_component_w =
            self.inner.nominal_electric_draw_w().unwrap_or(0.0) + pump_nominal_w;
        self.last_nominal_draw_w = (nominal_component_w > 0.0).then_some(nominal_component_w);

        // Per-component reactive (see `hvac::reactive`): the ground-loop pump
        // is a circulation pump motor (pf 0.84), not a cooling compressor.
        // The inner AirConditioner already pushed the compressor/fan/crankcase
        // reactive and reported it in its CoreOutput; the pump contribution is
        // added on top so the port and CoreOutput stay consistent.
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the ground-loop pump draws for the
        // energized fraction only. The inner unit books its own share.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(pump_w);
        let pump_w = availability.served(pump_w);
        let pump_q = self.pump_zip.reactive_var_cached(
            &self.pump_zip_pf_cache,
            pump_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        if pump_w > 0.0 || pump_q != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (pump_w),
                reactive_power_var: pump_q,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        // Publish pump power in telemetry.
        self.inner.publish_pump_power_kw(pump_w);

        // Rebuild the CoreOutput so it includes the pump's active and reactive
        // contribution (the inner CoreOutput covers only compressor + fan +
        // crankcase). This keeps port and CoreOutput consistent — the
        // debug-build validator would otherwise flag the pump delta.
        let inner_co = self.inner.core_output().clone();
        let inner_w = match inner_co.flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(kw)) => kw,
            Some(hares_types::ElectricPower::Bidirectional(kw)) => kw,
            _ => 0.0,
        };
        let inner_q = inner_co.flows.reactive_power_var.unwrap_or(0.0);
        let total_w = inner_w + pump_w;
        let total_q = inner_q + pump_q;
        // Fold the pump into the unit-total telemetry so port, CoreOutput, and
        // telemetry agree on both active and reactive power.
        self.inner.publish_total_electric_kw(total_w);
        self.inner.publish_total_reactive_kvar(total_q);
        let mut combined = inner_co;
        combined.flows.electric_w = Some(hares_types::ElectricPower::Consumption(total_w.max(0.0)));
        combined.flows.reactive_power_var = Some(total_q);
        self.core_output = combined;

        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        self.inner.telemetry()
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        self.inner.thermostat_band_class()
    }

    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        self.inner.thermostat_axes()
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        self.inner.thermostat_setpoint_state()
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        // Primary component: the compressor ZIP resolved by the inner
        // AirConditioner (the user "zip" sidecar is propagated to it); the
        // loop-pump component ZIP is secondary.
        self.inner.resolved_zip()
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn checkpoint_version() -> u32 {
        <AirConditioner as Equipment>::checkpoint_version()
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        self.inner.save_state()
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::EquipmentRollback::from_cooler_wrapper(
            self.inner.save_rollback_state()?,
            self.core_output.clone(),
            self.last_nominal_draw_w,
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        let Some(wrapper) = state.as_cooler_wrapper() else {
            return crate::ComponentRollback::Corrupted(HaresError::Equipment(format!(
                "GshpCooler rollback snapshot kind mismatch for equipment {:?}",
                self.descriptor.id
            )));
        };
        let status = self.inner.rollback_state(&wrapper.inner);
        if !matches!(status, crate::ComponentRollback::Corrupted(_)) {
            self.ports = self.inner.ports().to_vec();
        }
        if matches!(status, crate::ComponentRollback::Restored) {
            self.core_output.clone_from(&wrapper.core_output);
            self.last_nominal_draw_w = wrapper.last_nominal_draw_w;
        }
        status
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        self.inner.load_state(state)?;
        self.ports = self.inner.ports().to_vec();
        // The outer unit publishes its own `core_output` (folded with the
        // loop-pump contribution in step), so the restore must rebuild it,
        // not only the inner's. The pump's contribution depends on live
        // loop conditions not available at restore, so the restore-instant
        // output is the inner's restored output as-is — the same
        // contract-valid output the inner now publishes (its checkpoint
        // carried the faces). Without this, the outer field keeps its
        // construction default (all fields `None`) — a presence-rule
        // violation for every declared capability.
        self.core_output = self.inner.core_output().clone();
        // The restored output omits the pump, so the assembled base that
        // un-scales it is the inner's restored base: one moment, one pair
        // of faces (the pre-restore base included the pump and is not the
        // restored moment's).
        self.last_nominal_draw_w = self.inner.nominal_electric_draw_w();
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        self.inner.apply_signal(signal)
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        self.inner.ideal_target()
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        self.inner.preview_hvac_call(env)
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        self.inner
            .ideal_capacity_has_delivery(env, target_c, solved_capacity_w)
    }

    fn refresh_ideal_capacity_staging(&mut self, env: &EnvironmentState) {
        self.inner.refresh_ideal_capacity_staging(env);
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        self.inner.resolved_parameters()
    }

    fn take_health_counts(&mut self) -> hares_types::EquipmentHealthCounts {
        self.inner.take_health_counts()
    }

    fn drain_warnings(&mut self, out: &mut Vec<hares_types::Warning>) {
        self.inner.drain_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        self.inner.capture_continuity_state()
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        apply_continuity_to_cooler_wrapper(
            &mut self.inner,
            &self.descriptor,
            &mut self.core_output,
            &mut self.last_nominal_draw_w,
            state,
        )
    }
}

// ---------------------------------------------------------------------------
// Water-source heat pump cooler
// ---------------------------------------------------------------------------

pub struct WshpCooler {
    inner: AirConditioner,
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    core_output: CoreOutput,
    pump_loop_depth_m: f64,
    pump_pipe_diameter_m: f64,
    pump_flow_rate_m3_per_s: f64,
    pump_efficiency: f64,
    pump_motor_efficiency: f64,
    pump_system_head_loss_m: f64,
    /// Rule R1 reactive-only ZIP for the water-loop pump contribution:
    /// the pump motor component (pf 0.84, `hvac::reactive::LOOP_PUMP_ZIP`),
    /// honouring the unit-level pf=0 sentinel for the reactive side only
    /// (the pump's REAL response evaluates the physical row). The
    /// compressor/fan/crankcase
    /// reactive comes from the inner [`AirConditioner`].
    pump_zip: hares_physics::zip::ZipLoad,
    /// Memo of `pump_zip.pf`'s tangent, refreshed when `pump_zip` is
    /// (re)assigned.
    pump_zip_pf_cache: hares_physics::zip::PowerFactorCache,
    /// The moment's nominal component draw of the most recent step (the
    /// inner unit's assembled nominal plus the pump's pre-scaling draw):
    /// the premise aggregate's weight for this unit, which un-scales the
    /// stepped draw through the assembled response it reports. `None` when
    /// the step drew nothing.
    last_nominal_draw_w: Option<f64>,
    compressor_pair_id: Option<String>,
}

impl WshpCooler {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let mut inner = AirConditioner::new(config.clone());
        let wshp_type = crate::hvac::hvac_core::HvacEquipmentType::WshpHeatPumpCooling;
        inner.core.hvac.config.equipment_type = wshp_type;
        inner.core.hvac.config.airflow_m3_s_per_w = wshp_type.default_airflow_m3_s_per_w();
        // WSHP: compressor is indoors; no crankcase heater is modeled.
        inner.core.crankcase_rated_w = 0.0;
        inner.core.crankcase_threshold_c = f64::NEG_INFINITY;
        // Source temperature: constant entering water temperature.
        inner.core.source_temp = SourceTemperature::Constant(10.0);
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::HVAC_COOLING,
                equipment_type: Cow::Borrowed("WSHP Cooler"),
                zone: inner.descriptor().zone,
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
                telemetry_fields: inner.descriptor().telemetry_fields.clone(),
                zone_type: None,
            },
            ports: inner.ports().to_vec(),
            inner,
            core_output: CoreOutput::default(),
            pump_loop_depth_m: 60.0,
            pump_pipe_diameter_m: 0.025,
            pump_flow_rate_m3_per_s: 0.00019,
            pump_efficiency: 0.35,
            pump_motor_efficiency: 0.40,
            pump_system_head_loss_m: 3.0,
            pump_zip: hares_physics::zip::ZipLoad::constant_power(),
            pump_zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            last_nominal_draw_w: None,
            compressor_pair_id: None,
        }
    }

    fn typed_wshp_to_central_ac_config(
        source: &EquipmentConfig,
        hp_cfg: &HeatPumpCoolerConfig,
    ) -> crate::Result<EquipmentConfig> {
        let eir = hp_cfg
            .common
            .cooling_eir
            .or_else(|| {
                hp_cfg
                    .common
                    .stage_cooling_eirs
                    .as_ref()
                    .and_then(|eirs| eirs.last().copied())
            })
            .ok_or_else(|| {
                HaresError::Equipment(
                    "HeatPumpCoolerConfig requires cooling_eir or stage_cooling_eirs".to_string(),
                )
            })?;

        let capacity_w = hp_cfg
            .common
            .cooling_capacity_w
            .or_else(|| {
                hp_cfg
                    .common
                    .stage_cooling_capacities_w
                    .as_ref()
                    .and_then(|caps| caps.last().copied())
            })
            .unwrap_or(8_000.0);

        let mapped = CentralAirConditionerConfig {
            equipment_id: hp_cfg.common.equipment_id,
            zone_id: hp_cfg.common.zone_id,
            capacity_w,
            eir,
            shr: hp_cfg.common.shr,
            number_of_speeds: hp_cfg.effective_number_of_speeds(),
            speed_control_mode: hp_cfg.common.speed_control_mode,
            stage_capacities_w: hp_cfg.common.stage_cooling_capacities_w.clone(),
            stage_eirs: hp_cfg.common.stage_cooling_eirs.clone(),
            stage_shrs: hp_cfg.stage_shrs.clone(),
            fan_power_w: hp_cfg.common.fan_power_w,
            fan_power_w_per_cfm: hp_cfg.common.fan_power_w_per_cfm,
            setpoint: hp_cfg.common.setpoint.clone(),
            hysteresis_c: hp_cfg.common.hysteresis_c,
            airflow_m3_s_per_w: hp_cfg.common.airflow_m3_s_per_w,
            design_airflow_m3_s: hp_cfg.common.design_airflow_m3_s,
            fraction_load_served: hp_cfg.common.fraction_cooling_load_served,
            // Water-source coolers have no crankcase heater; the explicit
            // zero keeps the mapped central-AC default out of the unit.
            crankcase_heater_w: Some(0.0),
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: hp_cfg.common.duct.clone(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: hp_cfg.common.biquadratic_x1_min,
            biquadratic_x1_max: hp_cfg.common.biquadratic_x1_max,
            biquadratic_x2_min: hp_cfg.common.biquadratic_x2_min,
            biquadratic_x2_max: hp_cfg.common.biquadratic_x2_max,
            ff_min: hp_cfg.common.ff_min,
            ff_max: hp_cfg.common.ff_max,
            plf_min: hp_cfg.common.plf_min,
            plf_max: hp_cfg.common.plf_max,
            capacity_biquadratic_coeffs: hp_cfg.common.capacity_biquadratic_coeffs.clone(),
            eir_biquadratic_coeffs: hp_cfg.common.eir_biquadratic_coeffs.clone(),
            eir_plr_coefficients: hp_cfg.common.eir_plr_coefficients.clone(),
            cap_ff_coeffs: hp_cfg.common.cap_ff_coeffs.clone(),
            eir_ff_coeffs: hp_cfg.common.eir_ff_coeffs.clone(),
            curves: hp_cfg.common.curves.clone(),
            secondary_pf: hp_cfg.common.secondary_pf.and_then(|pf| pf.fan_only()),
            charge_defect_ratio: hp_cfg.common.charge_defect_ratio,
            plf_cd: hp_cfg.common.plf_cd,
            // WSHP: compressor is indoors on a water loop; OAT lockout does not apply.
            min_oat_compressor_cooling_c: None,
            economizer: None,
        };

        let mut cfg = EquipmentConfig::from_typed(
            source.name.clone(),
            "Air Conditioner".to_string(),
            mapped,
        )?;
        // Propagate the instance ZIP/power-factor sidecar so overrides on the
        // original HP cooler config (e.g. a pf-0 sentinel for Rule R1 twin
        // tests, or a user "zip" override) reach the inner AirConditioner that
        // resolves its ZIP through the mapped "Air Conditioner" config.
        cfg.zip = source.zip;
        cfg.zone_map = source.zone_map.clone();
        cfg.zone_capacitance_j_per_k = source.zone_capacitance_j_per_k;
        cfg.electrical_bus_id = source.electrical_bus_id;
        cfg.hvac_sequence_rank = source.hvac_sequence_rank;
        cfg.hvac_is_backup = source.hvac_is_backup;
        cfg.source_system_id = source.source_system_id.clone();
        cfg.distribution_system_idref = source.distribution_system_idref.clone();
        cfg.hvac_controller = source.hvac_controller;
        Ok(cfg)
    }
}

impl Equipment for WshpCooler {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        self.inner.shared_design_airflow_m3_s()
    }

    fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
        self.inner.set_shared_design_airflow_m3_s(airflow_m3_s);
    }

    fn shared_airflow_info(&self) -> Option<crate::SharedAirflowInfo> {
        self.inner.shared_airflow_info()
    }

    fn compressor_pair_id(&self) -> Option<&str> {
        self.compressor_pair_id.as_deref()
    }

    fn cooling_min_oat_c(&self) -> Option<f64> {
        Some(self.inner.cooling_min_oat_c())
    }

    fn hvac_load_fraction(&self) -> Option<f64> {
        self.inner.hvac_load_fraction()
    }

    fn hvac_load_to_setpoint(&self, time_res_s: i64) -> Option<bool> {
        self.inner.hvac_load_to_setpoint(time_res_s)
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        self.inner.validate_signal(signal)
    }

    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        self.inner.hvac_controller()
    }

    fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
    ) -> crate::Result<ResolvedHvacController> {
        self.inner.prepare_hvac_controller_update(update)
    }

    fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
        self.inner.apply_hvac_controller(update)
    }

    fn supports_duct_sealing(&self) -> bool {
        self.inner.supports_duct_sealing()
    }

    fn duct_distribution(&self) -> Option<hares_types::ResolvedDuctDistribution> {
        self.inner.duct_distribution()
    }

    fn prepare_duct_sealing_update(
        &self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<hares_types::ResolvedDuctDistribution> {
        self.inner.prepare_duct_sealing_update(update)
    }

    fn apply_duct_sealing(
        &mut self,
        update: hares_types::DuctSealingUpdate,
    ) -> crate::Result<bool> {
        let changed = self.inner.apply_duct_sealing(update)?;
        if changed {
            self.ports = self.inner.ports().to_vec();
        }
        Ok(changed)
    }

    fn hvac_sequence_rank(&self) -> Option<u32> {
        self.inner.hvac_sequence_rank()
    }

    fn hvac_is_backup(&self) -> bool {
        self.inner.hvac_is_backup()
    }

    fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.inner.set_sequential_allocation_mode(enabled);
    }

    fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.inner.set_duct_step_context(ctx);
    }

    fn reset_stochastic_state(&mut self) {
        // The thermostat's schedule setpoint sources at their seeds and
        // cursors: the warm-up boundary's call, so production reads them
        // from the construction position.
        self.inner.core.reset_stochastic_state();
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        self.inner.schedule_column_indices()
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        self.inner.remap_schedule_columns(remaps)
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        self.inner.prepare_control(env)
    }

    fn descriptor(&self) -> &hares_types::EquipmentDescriptor {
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
        let typed_hp_cfg =
            require_typed_with_source_context::<HeatPumpCoolerConfig>(config, "WSHP Cooler")?;
        resolve_served_zone(config, self.descriptor.zone)?;
        typed_hp_cfg.validate()?;
        if let Some(w) = typed_hp_cfg.crankcase_heater_w
            && w > 0.0
        {
            return Err(HaresError::Equipment(format!(
                "{}: crankcase_heater_w={w} is not applicable; a water-source heat pump \
                 has no crankcase heater",
                config.name
            )));
        }
        let mapped = Self::typed_wshp_to_central_ac_config(config, &typed_hp_cfg)?;
        self.inner.init(&mapped, env)?;
        self.compressor_pair_id = typed_hp_cfg.common.compressor_pair_id.clone();
        self.descriptor.zone = self.inner.descriptor().zone;
        self.ports = self.inner.ports().to_vec();
        // WSHP: compressor is indoors; no crankcase heater needed.
        self.inner.core.crankcase_rated_w = 0.0;
        self.inner.core.crankcase_threshold_c = f64::NEG_INFINITY;

        self.pump_loop_depth_m = typed_hp_cfg
            .common
            .pump_loop_depth_m
            .unwrap_or(self.pump_loop_depth_m);
        self.pump_pipe_diameter_m = typed_hp_cfg
            .common
            .pump_pipe_diameter_m
            .unwrap_or(self.pump_pipe_diameter_m);
        self.pump_flow_rate_m3_per_s = typed_hp_cfg
            .common
            .pump_flow_rate_m3_per_s
            .unwrap_or(self.pump_flow_rate_m3_per_s);
        self.pump_efficiency = typed_hp_cfg
            .common
            .pump_efficiency
            .unwrap_or(self.pump_efficiency);
        self.pump_motor_efficiency = typed_hp_cfg
            .common
            .pump_motor_efficiency
            .unwrap_or(self.pump_motor_efficiency);
        self.pump_system_head_loss_m = typed_hp_cfg
            .common
            .pump_system_head_loss_m
            .unwrap_or(self.pump_system_head_loss_m);

        if let Some(ewt) = typed_hp_cfg.common.enter_water_temp_c {
            self.inner.core.source_temp = SourceTemperature::Constant(ewt);
        }

        let resolved = crate::config::resolve_reactive_zip(config)?;
        self.pump_zip = crate::hvac::reactive::secondary_motor_zip(
            &resolved,
            crate::hvac::reactive::secondary_motor_zip_with_pf(
                crate::hvac::reactive::LOOP_PUMP_ZIP,
                typed_hp_cfg.common.secondary_pf.and_then(|pf| pf.pump),
            ),
        );
        self.pump_zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.pump_zip.pf);
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        self.inner.update_control(env)
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.inner.step(env, dt, ports)?;

        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the pump motor's draw evaluates its pump-motor row
        // at the ACTUAL bus voltage. The declared load fraction no longer
        // scales the pump draw; a zero fraction is held in `Standby` by the
        // inner control pass, so the compressor never runs.
        let compressor_ran = self.inner.core.last_cooling_rtf > 0.0;
        let pump_nominal_w = if compressor_ran {
            hares_physics::pump::compute_ground_loop_pump_power_w(
                self.pump_loop_depth_m,
                self.pump_pipe_diameter_m,
                self.pump_flow_rate_m3_per_s,
                self.pump_efficiency,
                self.pump_motor_efficiency,
                self.pump_system_head_loss_m,
            )
        } else {
            0.0
        };
        let pump_w = if compressor_ran {
            pump_nominal_w
                // The physical pump-motor row, the sentinel or not:
                // pf = 0.0 is reactive-only and must never flatten the
                // pump's real response.
                * crate::hvac::reactive::secondary_motor_real_multiplier(
                    &crate::hvac::reactive::LOOP_PUMP_ZIP,
                    env.grid.bus_voltage_pu(self.electrical_bus_id()),
                )
        } else {
            0.0
        };
        // The moment's nominal component draw: the inner unit's assembled
        // nominal (its components' pre-scaling sum) plus the pump's
        // pre-scaling draw. The premise aggregate weights this unit by it
        // and answers the assembled response, the combined scaled draw
        // over it.
        let nominal_component_w =
            self.inner.nominal_electric_draw_w().unwrap_or(0.0) + pump_nominal_w;
        self.last_nominal_draw_w = (nominal_component_w > 0.0).then_some(nominal_component_w);

        // Per-component reactive (see `hvac::reactive`): the water-loop pump
        // is a circulation pump motor (pf 0.84), not a cooling compressor.
        // See GshpCooler::step for the full rationale.
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the water-loop pump draws for the
        // energized fraction only. The inner unit books its own share.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(pump_w);
        let pump_w = availability.served(pump_w);
        let pump_q = self.pump_zip.reactive_var_cached(
            &self.pump_zip_pf_cache,
            pump_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        if pump_w > 0.0 || pump_q != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: (pump_w),
                reactive_power_var: pump_q,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        self.inner.publish_pump_power_kw(pump_w);

        // Rebuild the CoreOutput so it includes the pump's active and reactive
        // contribution (the inner CoreOutput covers only compressor + fan +
        // crankcase). This keeps port and CoreOutput consistent.
        let inner_co = self.inner.core_output().clone();
        let inner_w = match inner_co.flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(kw)) => kw,
            Some(hares_types::ElectricPower::Bidirectional(kw)) => kw,
            _ => 0.0,
        };
        let inner_q = inner_co.flows.reactive_power_var.unwrap_or(0.0);
        let total_w = inner_w + pump_w;
        let total_q = inner_q + pump_q;
        self.inner.publish_total_electric_kw(total_w);
        self.inner.publish_total_reactive_kvar(total_q);
        let mut combined = inner_co;
        combined.flows.electric_w = Some(hares_types::ElectricPower::Consumption(total_w.max(0.0)));
        combined.flows.reactive_power_var = Some(total_q);
        self.core_output = combined;

        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        self.inner.telemetry()
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        self.inner.thermostat_band_class()
    }

    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        self.inner.thermostat_axes()
    }

    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        self.inner.thermostat_setpoint_state()
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        // Primary component: the compressor ZIP resolved by the inner
        // AirConditioner (the user "zip" sidecar is propagated to it); the
        // loop-pump component ZIP is secondary.
        self.inner.resolved_zip()
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn checkpoint_version() -> u32 {
        <AirConditioner as Equipment>::checkpoint_version()
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        self.inner.save_state()
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::EquipmentRollback::from_cooler_wrapper(
            self.inner.save_rollback_state()?,
            self.core_output.clone(),
            self.last_nominal_draw_w,
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        let Some(wrapper) = state.as_cooler_wrapper() else {
            return crate::ComponentRollback::Corrupted(HaresError::Equipment(format!(
                "WshpCooler rollback snapshot kind mismatch for equipment {:?}",
                self.descriptor.id
            )));
        };
        let status = self.inner.rollback_state(&wrapper.inner);
        if !matches!(status, crate::ComponentRollback::Corrupted(_)) {
            self.ports = self.inner.ports().to_vec();
        }
        if matches!(status, crate::ComponentRollback::Restored) {
            self.core_output.clone_from(&wrapper.core_output);
            self.last_nominal_draw_w = wrapper.last_nominal_draw_w;
        }
        status
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        self.inner.load_state(state)?;
        self.ports = self.inner.ports().to_vec();
        // Same outer-field rebuild as the ground-source cooler: the unit
        // publishes its own `core_output` (pump-folded in step), so the
        // restore rebuilds it from the inner's restored, contract-valid
        // output rather than leaving the construction default (all fields
        // `None`) — a presence-rule violation for every declared
        // capability.
        self.core_output = self.inner.core_output().clone();
        // The restored output omits the pump, so the assembled base that
        // un-scales it is the inner's restored base.
        self.last_nominal_draw_w = self.inner.nominal_electric_draw_w();
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        self.inner.apply_signal(signal)
    }

    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        self.inner.ideal_target()
    }

    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        self.inner.preview_hvac_call(env)
    }

    fn ideal_capacity_has_delivery(
        &self,
        env: &EnvironmentState,
        target_c: f64,
        solved_capacity_w: f64,
    ) -> bool {
        self.inner
            .ideal_capacity_has_delivery(env, target_c, solved_capacity_w)
    }

    fn refresh_ideal_capacity_staging(&mut self, env: &EnvironmentState) {
        self.inner.refresh_ideal_capacity_staging(env);
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        self.inner.resolved_parameters()
    }

    fn take_health_counts(&mut self) -> hares_types::EquipmentHealthCounts {
        self.inner.take_health_counts()
    }

    fn drain_warnings(&mut self, out: &mut Vec<hares_types::Warning>) {
        self.inner.drain_warnings(out);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        self.inner.capture_continuity_state()
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        apply_continuity_to_cooler_wrapper(
            &mut self.inner,
            &self.descriptor,
            &mut self.core_output,
            &mut self.last_nominal_draw_w,
            state,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::telemetry_keys as tk;
    use hares_types::{
        ControlCapabilities, ControlSignal, EndUse, EnvironmentState, ExecutionStage, FuelType,
        GridState, HvacControllerMetadata, OperatingMode, PortSlots, ThermalAccumulator,
        WeatherState, ZoneId, ZoneState,
    };

    use super::{
        super::super::super::Equipment, super::super::super::EquipmentConfig, GshpCooler, HpCooler,
        WshpCooler,
    };
    use crate::EquipmentRegistry;
    use crate::HvacSetpointConfig;
    use crate::config::ConfigPayload;
    use crate::hvac::SpeedControlMode;
    use crate::hvac::cooling_conservation::{
        assert_cooling_delivers_full_nameplate, sample_cooling_step,
    };

    fn dynamic_duct_config(duct_zone_id: Option<u16>, dse_cool: Option<f64>) -> crate::DuctConfig {
        crate::DuctConfig {
            dse_cool,
            duct_zone_id,
            duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
            duct_house_volume_m3: Some(500.0),
            duct_supply_leakage_frac: Some(0.05),
            duct_return_leakage_frac: Some(0.03),
            duct_supply_ua_w_k: Some(25.0),
            duct_return_ua_w_k: Some(12.0),
            duct_supply_area_m2: Some(20.0),
            duct_return_area_m2: Some(10.0),
            duct_supply_r_m2_k_w: Some(1.0),
            duct_return_r_m2_k_w: Some(1.0),
            ..crate::DuctConfig::default()
        }
    }

    fn static_duct_config(duct_zone_id: Option<u16>) -> crate::DuctConfig {
        crate::DuctConfig {
            duct_zone_id,
            duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
            duct_house_volume_m3: Some(500.0),
            duct_supply_leakage_frac: Some(0.05),
            duct_return_leakage_frac: Some(0.03),
            duct_supply_area_m2: Some(20.0),
            duct_return_area_m2: Some(10.0),
            duct_supply_r_m2_k_w: Some(1.0),
            duct_return_r_m2_k_w: Some(1.0),
            ..crate::DuctConfig::default()
        }
    }

    fn dynamic_cooler_config(class: &str, duct: crate::DuctConfig) -> EquipmentConfig {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.duct = duct;
        typed.common.shr = Some(0.75);
        typed.common.fan_power_w = Some(300.0);
        typed.common.hysteresis_c = Some(1.0);
        typed.common.capacity_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        typed.common.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        EquipmentConfig::from_typed("dynamic HP cooler".to_string(), class.to_string(), typed)
            .unwrap()
    }

    fn dynamic_cooling_env() -> EnvironmentState {
        let mut env = cooling_env(27.0, 38.0);
        env.weather.outdoor_humidity_ratio = 0.014;
        env.zones.push(ZoneState {
            id: ZoneId(2),
            temperature_c: 30.0,
            humidity_ratio: 0.006,
            volume_m3: 80.0,
        });
        env.time_res = ChronoDuration::seconds(900);
        env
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

    fn cooling_env(zone_temp_c: f64, outdoor_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.010,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_c,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 15.0,
                sky_temp_c: 20.0,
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
                .with_ymd_and_hms(2026, 7, 15, 14, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn base_config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "HP Cooler".to_string(),
            "ASHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                reject_unknown_keys: crate::RejectUnknownKeys,
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    equipment_id: None,
                    zone_id: Some(1),
                    heating_capacity_w: None,
                    heating_eir: None,
                    stage_heating_capacities_w: None,
                    stage_heating_eirs: None,
                    backup_fuel: None,
                    backup_capacity_w: None,
                    backup_eir: None,
                    fraction_heating_load_served: None,
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    stage_cooling_capacities_w: None,
                    stage_cooling_eirs: None,
                    fraction_cooling_load_served: None,
                    number_of_speeds: 1,
                    is_mini_split: false,
                    shr: None,
                    fan_power_w: None,
                    fan_power_w_per_cfm: None,
                    airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
                    setpoint: HvacSetpointConfig::default(),
                    hysteresis_c: None,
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
                stage_shrs: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                min_oat_cooling_c: 10.0,
                crankcase_capacity_curve_coeffs: None,
            },
        )
        .unwrap()
    }

    fn typed_config(data: serde_json::Value, ochre_class: &str) -> EquipmentConfig {
        EquipmentConfig::with_payload(
            "HP Cooler".to_string(),
            ochre_class.to_string(),
            ConfigPayload::Typed {
                type_name: "ASHP Cooler".to_string(),
                version: 1,
                data,
            },
        )
    }

    #[test]
    fn heat_pump_cooler_wrappers_forward_duct_step_context_to_the_inner_unit() {
        let ctx = hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.018,
            mechanical_supply_m3_s: 0.0,
            mechanical_exhaust_m3_s: 0.025,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Exhaust,
        };
        let ashp_cfg = single_stage_cooler_config("ASHP Cooler");
        let mut ashp = HpCooler::ashp_cooler(ashp_cfg);
        ashp.set_duct_step_context(ctx);
        assert_eq!(ashp.inner.core.hvac.duct_step_context, ctx);

        let gshp_cfg = single_stage_cooler_config("GSHP Cooler");
        let mut gshp = GshpCooler::new(gshp_cfg);
        gshp.set_duct_step_context(ctx);
        assert_eq!(gshp.inner.core.hvac.duct_step_context, ctx);

        let wshp_cfg = single_stage_cooler_config("WSHP Cooler");
        let mut wshp = WshpCooler::new(wshp_cfg);
        wshp.set_duct_step_context(ctx);
        assert_eq!(wshp.inner.core.hvac.duct_step_context, ctx);
    }

    /// The served zone's thermal capacitance the dwelling hands a heat pump
    /// cooler reaches the inner air conditioner, where the equivalent
    /// battery model reads it, for every cooler wrapper.
    #[test]
    fn heat_pump_coolers_pass_zone_capacitance_to_the_inner_air_conditioner() {
        let config_for = |class: &str| {
            let mut cfg = single_stage_cooler_config(class);
            cfg.zone_capacitance_j_per_k = 2.5 * 3.6e6;
            cfg
        };
        let env = cooling_env(21.0, 10.0);

        let cfg = config_for("ASHP Cooler");
        let mut ashp = HpCooler::ashp_cooler(cfg.clone());
        ashp.init(&cfg, &env).unwrap();
        let cfg = config_for("GSHP Cooler");
        let mut gshp = GshpCooler::new(cfg.clone());
        gshp.init(&cfg, &env).unwrap();
        let cfg = config_for("WSHP Cooler");
        let mut wshp = WshpCooler::new(cfg.clone());
        wshp.init(&cfg, &env).unwrap();

        for (class, capacitance) in [
            ("ASHP", ashp.inner.core.hvac.config.zone_capacitance_j_per_k),
            ("GSHP", gshp.inner.core.hvac.config.zone_capacitance_j_per_k),
            ("WSHP", wshp.inner.core.hvac.config.zone_capacitance_j_per_k),
        ] {
            assert_eq!(
                capacitance, 9000000.0,
                "{class} cooler dropped the zone capacitance"
            );
        }
    }

    /// Typed thermostat lockouts govern the public control behavior of every
    /// heat-pump cooler wrapper instead of being reset by the adapter.
    #[test]
    fn heat_pump_coolers_preserve_typed_thermostat_lockout_config() {
        fn config(
            class: &str,
            min_cycle_time_s: f64,
            min_on_time_s: f64,
            min_off_time_s: f64,
        ) -> EquipmentConfig {
            let mut typed = single_stage_cooler_config(class)
                .typed::<crate::HeatPumpCoolerConfig>()
                .unwrap()
                .clone();
            typed.common.setpoint.cooling_setpoint_c = Some(24.0);
            typed.common.setpoint.min_cycle_time_s = Some(min_cycle_time_s);
            typed.common.setpoint.min_on_time_s = Some(min_on_time_s);
            typed.common.setpoint.min_off_time_s = Some(min_off_time_s);
            EquipmentConfig::from_typed(class.to_string(), class.to_string(), typed).unwrap()
        }

        fn set_cooling_setpoint(eq: &mut dyn Equipment, setpoint_c: f64) {
            eq.apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(setpoint_c),
                deadband_c: None,
            })
            .unwrap();
        }

        fn advance(
            eq: &mut dyn Equipment,
            env: &mut EnvironmentState,
            seconds: i64,
        ) -> OperatingMode {
            env.current_time += ChronoDuration::seconds(seconds);
            let mode = eq.update_control(env);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(env, Duration::from_secs(60), &mut ports).unwrap();
            mode
        }

        fn assert_mode(
            eq: &mut dyn Equipment,
            env: &mut EnvironmentState,
            seconds: i64,
            expected: OperatingMode,
            class: &str,
            stage: &str,
        ) {
            let actual = advance(eq, env, seconds);
            assert_eq!(actual, expected, "{class}: {stage} at {}", env.current_time);
        }

        macro_rules! check {
            ($class:literal, $constructor:expr) => {{
                let cfg = config($class, 0.0, 180.0, 240.0);
                let mut env = cooling_env(28.0, 35.0);
                let mut eq = $constructor(cfg.clone());
                eq.init(&cfg, &env).unwrap();
                assert_mode(
                    &mut eq,
                    &mut env,
                    0,
                    OperatingMode::Cooling,
                    $class,
                    "initial call",
                );
                set_cooling_setpoint(&mut eq, 35.0);
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Cooling,
                    $class,
                    "min-on 60",
                );
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Cooling,
                    $class,
                    "min-on 120",
                );
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Off,
                    $class,
                    "min-on release",
                );
                set_cooling_setpoint(&mut eq, 24.0);
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Off,
                    $class,
                    "min-off 60",
                );
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Off,
                    $class,
                    "min-off 120",
                );
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Off,
                    $class,
                    "min-off 180",
                );
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Cooling,
                    $class,
                    "min-off release",
                );

                let cfg = config($class, 300.0, 0.0, 0.0);
                let mut env = cooling_env(28.0, 35.0);
                let mut eq = $constructor(cfg.clone());
                eq.init(&cfg, &env).unwrap();
                assert_mode(
                    &mut eq,
                    &mut env,
                    0,
                    OperatingMode::Cooling,
                    $class,
                    "cycle initial call",
                );
                set_cooling_setpoint(&mut eq, 35.0);
                for elapsed in [60, 120, 180, 240] {
                    assert_mode(
                        &mut eq,
                        &mut env,
                        60,
                        OperatingMode::Cooling,
                        $class,
                        &format!("cycle off hold {elapsed}"),
                    );
                }
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Off,
                    $class,
                    "cycle off release",
                );
                set_cooling_setpoint(&mut eq, 24.0);
                assert_mode(
                    &mut eq,
                    &mut env,
                    60,
                    OperatingMode::Off,
                    $class,
                    "cycle on hold",
                );
                assert_mode(
                    &mut eq,
                    &mut env,
                    240,
                    OperatingMode::Cooling,
                    $class,
                    "cycle on release",
                );
            }};
        }
        check!("ASHP Cooler", HpCooler::ashp_cooler);
        check!("GSHP Cooler", GshpCooler::new);
        check!("WSHP Cooler", WshpCooler::new);
    }

    /// A typed heat-pump cooler config with one cooling stage.
    fn single_stage_cooler_config(equipment_type: &str) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            equipment_type.to_string(),
            equipment_type.to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    enter_water_temp_c: Some(20.0),
                    zone_id: Some(1),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// Every heat-pump cooler wrapper forwards `Equipment::prepare_control`
    /// to its inner air conditioner and routes `reset_stochastic_state`
    /// through the core, so the transient preview is dropped across trait
    /// dispatch.
    #[test]
    fn heat_pump_coolers_forward_prepare_control_and_clear_preview_on_reset() {
        // Init at a zone inside the deadband leaves the committed latch
        // Deadband; the hot step then previews a cooling call the reset must
        // drop, falling back to the still-Deadband latch.
        let cool_env = cooling_env(21.0, 35.0);
        let hot_env = cooling_env(28.0, 35.0);

        // All three cooler types take the unified fine-timestep ideal path,
        // so the preview target is observable with no thermostat override.
        macro_rules! check {
            ($equipment_type:expr, $constructor:expr) => {{
                let cfg = single_stage_cooler_config($equipment_type);
                let mut eq = $constructor(cfg.clone());
                eq.init(&cfg, &cool_env).unwrap();
                assert!(
                    !eq.inner
                        .core
                        .hvac
                        .thermostat_fsm
                        .thermostat
                        .use_ideal_capacity,
                    "{}: the fixture must not rely on the thermostat ideal override",
                    $equipment_type
                );
                eq.prepare_control(&hot_env);
                assert!(
                    eq.ideal_target().is_some(),
                    "{}: prepare_control must publish the previewed cooling target",
                    $equipment_type
                );
                eq.reset_stochastic_state();
                assert!(
                    eq.ideal_target().is_none(),
                    "{}: reset must drop the preview so the solver reads the committed latch",
                    $equipment_type
                );
            }};
        }
        check!("ASHP Cooler", HpCooler::ashp_cooler);
        check!("GSHP Cooler", GshpCooler::new);
        check!("WSHP Cooler", WshpCooler::new);
    }

    /// Direct 60 s GSHP and WSHP cooling wraps route to ideal capacity without
    /// the thermostat override: each publishes an ideal target, delivers the
    /// solver's net-sensible request, and keeps its source-temperature model
    /// (rising borehole entering water for GSHP, constant loop temperature for
    /// WSHP).
    #[test]
    fn gshp_and_wshp_cooling_wrappers_deliver_requests_at_fine_timestep() {
        const REQUEST_W: f64 = -4_000.0;
        macro_rules! check {
            ($class:literal, $constructor:expr, $is_borehole:expr) => {{
                let cfg = single_stage_cooler_config($class);
                let env = cooling_env(28.0, 35.0);
                assert_eq!(
                    env.time_res,
                    ChronoDuration::seconds(60),
                    "fixture must run at a 60 s timestep"
                );
                let mut eq = $constructor(cfg.clone());
                eq.init(&cfg, &env).unwrap();
                assert!(
                    !eq.inner
                        .core
                        .hvac
                        .thermostat_fsm
                        .thermostat
                        .use_ideal_capacity,
                    "{}: the 60 s routing must not need a thermostat override",
                    $class
                );
                eq.prepare_control(&env);
                assert!(
                    eq.ideal_target().is_some(),
                    "{}: a 60 s cooling call must expose the solver target",
                    $class
                );
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: REQUEST_W,
                    degraded: false,
                })
                .unwrap();
                assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
                let source_before = eq.inner.core.source_temp.compute(&env);
                let mut ports = PortSlots::from_declarations(eq.ports());
                eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
                let source_after = eq.inner.core.source_temp.compute(&env);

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
                        source_after > source_before,
                        "{}: rejected heat must raise the borehole entering water temperature from {} to {}",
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
        check!("GSHP Cooler", GshpCooler::new, true);
        check!("WSHP Cooler", WshpCooler::new, false);
    }

    /// Every heat-pump cooler wrapper reports the top stage of a two-stage
    /// ladder: `rated_capacity_w` is the ladder's maximum delivery point and
    /// `rated_eir` its top-stage EIR, with the scalar `cooling_eir` omitted
    /// so the value resolves from `stage_cooling_eirs`.
    #[test]
    fn coolers_report_the_top_stage_rated_capacity_and_eir() {
        for class in ["ASHP Cooler", "GSHP Cooler", "WSHP Cooler"] {
            let mut typed = base_config()
                .typed::<crate::HeatPumpCoolerConfig>()
                .expect("HeatPumpCoolerConfig");
            typed.common.cooling_capacity_w = None;
            typed.common.cooling_eir = None;
            typed.common.stage_cooling_capacities_w = Some(vec![6_000.0, 9_000.0]);
            typed.common.stage_cooling_eirs = Some(vec![0.30, 0.25]);
            typed.common.number_of_speeds = 2;
            typed.common.enter_water_temp_c = Some(20.0);
            let cfg =
                EquipmentConfig::from_typed("HP Cooler".to_string(), class.to_string(), typed)
                    .unwrap_or_else(|error| panic!("{class} two-stage config builds: {error}"));

            let mut eq: Box<dyn Equipment> = match class {
                "ASHP Cooler" => Box::new(HpCooler::ashp_cooler(cfg.clone())),
                "GSHP Cooler" => Box::new(GshpCooler::new(cfg.clone())),
                "WSHP Cooler" => Box::new(WshpCooler::new(cfg.clone())),
                _ => unreachable!("the case list names every cooler wrapper"),
            };
            let environment = cooling_env(26.0, 30.0);
            eq.init(&cfg, &environment)
                .unwrap_or_else(|error| panic!("{class} two-stage init succeeds: {error}"));

            let value = |name: &str| {
                eq.resolved_parameters()
                    .iter()
                    .find(|parameter| parameter.name == name)
                    .unwrap_or_else(|| panic!("{class} must report {name}"))
                    .value
            };
            assert_eq!(
                value("rated_capacity_w"),
                9_000.0,
                "{class} must report the top stage's capacity, not Stage 0's 6_000 W"
            );
            assert_eq!(
                value("rated_eir"),
                0.25,
                "{class} must report the top stage's EIR, not Stage 0's 0.30"
            );
        }
    }

    /// Zone above cooling setpoint -- cooler must remove heat (negative thermal
    /// contribution) and draw positive electrical power.
    #[test]
    fn ashp_cooler_cools_when_zone_above_setpoint() {
        let cfg = base_config();
        let mut eq = HpCooler::ashp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0); // zone well above 24 C setpoint
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // Cooling removes heat: thermal contribution to zone is negative
        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "expected negative sensible gain (cooling), got {}",
            ports.thermal[0].sensible_gain_w
        );
        // Compressor + fan draws electricity
        assert!(
            ports.electrical.net_active_w() > 0.0,
            "expected positive electrical draw, got {}",
            ports.electrical.net_active_w()
        );
    }

    /// mshp_cooler() must produce valid equipment with correct type label and
    /// end-use, proving the constructor path is distinct from ashp_cooler().
    #[test]
    fn mshp_cooler_construction_produces_valid_descriptor() {
        let cfg = base_config();
        let eq = HpCooler::mshp_cooler(cfg);

        assert_eq!(eq.descriptor().equipment_type, "MSHP Cooler");
        assert_eq!(eq.descriptor().end_use, EndUse::HVAC_COOLING);
        assert_eq!(eq.descriptor().fuel, FuelType::Electric);
        assert_eq!(eq.descriptor().stage, ExecutionStage::Thermal);
        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(ControlCapabilities::THERMAL_SETPOINT)
        );
        // Must have at least one port for thermal and one for electrical
        assert!(
            eq.ports().len() >= 2,
            "expected at least 2 ports, got {}",
            eq.ports().len()
        );
    }

    /// Every heat-pump cooler wrapper exposes the inner unit's external
    /// capacity-fraction control instead of rejecting it at its own descriptor.
    #[test]
    fn cooler_wrappers_accept_max_capacity_fraction_control() {
        let env = cooling_env(21.0, 35.0);
        let cfg = base_config();
        macro_rules! assert_capacity_control {
            ($equipment:expr, $class:literal) => {{
                let mut equipment = $equipment;
                equipment.init(&cfg, &env).unwrap();
                equipment
                    .apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
                    .unwrap_or_else(|err| {
                        panic!("{} rejected max-capacity control: {err}", $class)
                    });
                assert!(
                    equipment
                        .descriptor()
                        .control_capabilities
                        .contains(ControlCapabilities::MAX_CAPACITY_FRACTION),
                    "{} does not declare max-capacity control",
                    $class
                );
                assert_eq!(
                    equipment.inner.core.hvac.control.max_capacity_fraction, 0.5,
                    "{} did not forward max-capacity control",
                    $class
                );
            }};
        }
        assert_capacity_control!(HpCooler::ashp_cooler(cfg.clone()), "ASHP");
        assert_capacity_control!(HpCooler::mshp_cooler(cfg.clone()), "MSHP");
        assert_capacity_control!(GshpCooler::new(cfg.clone()), "GSHP");
        assert_capacity_control!(WshpCooler::new(cfg.clone()), "WSHP");
    }

    /// A malformed `setpoint.heating_setpoint_source` fails each heat-pump
    /// cooler wrapper through the contextual source parser before the typed
    /// config is mapped to the inner air conditioner, naming the equipment,
    /// key, received value, and serde error.
    #[test]
    fn cooler_wrappers_reject_a_malformed_setpoint_source_with_their_config_context() {
        let mut cfg = base_config();
        if let ConfigPayload::Typed { data, .. } = &mut cfg.payload {
            data["setpoint"] = serde_json::json!({
                "heating_setpoint_source": {
                    "kind": "daily_profile",
                    "weekday": vec![20.0; 24],
                    "weekend": vec![20.0; 24],
                    "typo_field": 1,
                }
            });
        }
        let env = cooling_env(21.0, 35.0);
        macro_rules! assert_malformed_source {
            ($class:literal, $equipment:expr) => {{
                let mut eq = $equipment;
                let err = eq
                    .init(&cfg, &env)
                    .expect_err("a malformed setpoint source must fail init");
                let message = err.to_string();
                assert!(
                    message.contains("HP Cooler: heating_setpoint_source"),
                    "{} names the equipment and config key: {message}",
                    $class
                );
                assert!(
                    message.contains("\"weekday\"")
                        && message.contains("typo_field")
                        && message.contains("unknown field"),
                    "{} carries the received value and serde failure: {message}",
                    $class
                );
            }};
        }
        assert_malformed_source!("ASHP", HpCooler::ashp_cooler(cfg.clone()));
        assert_malformed_source!("GSHP", GshpCooler::new(cfg.clone()));
        assert_malformed_source!("WSHP", WshpCooler::new(cfg.clone()));
    }

    /// An explicit mini-split cooling ladder, rather than the generated
    /// four-speed declaration, determines the matching flow-curve count.
    #[test]
    fn mshp_cooler_accepts_flow_fraction_curves_matching_custom_stage_table() {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.is_mini_split = true;
        typed.common.stage_cooling_capacities_w = Some(vec![4_000.0, 8_000.0]);
        typed.common.stage_cooling_eirs = Some(vec![0.33, 0.33]);
        typed.common.capacity_biquadratic_coeffs = Some("[[2.0,0,0,0,0,0]]".to_string());
        typed.common.eir_biquadratic_coeffs = Some("[[0.5,0,0,0,0,0]]".to_string());
        typed.common.cap_ff_coeffs = Some("[[0.5,0.5,0.0],[0.8,0.4,0.0]]".to_string());
        typed.common.eir_ff_coeffs = Some("[[1.0,0.0,0.0],[0.6,0.2,0.0]]".to_string());
        let cfg = EquipmentConfig::from_typed(
            "mshp_custom_stages".to_string(),
            "MSHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        eq.init(&cfg, &cooling_env(24.0, 35.0))
            .expect("two flow-fraction curves match the two custom cooling stages");

        assert_eq!(eq.inner.core.hvac.config.cooling_capacities_w.len(), 2);
        assert_eq!(
            eq.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal,
            "the explicit two-stage ladder must retain mini-split modulation"
        );
        let (_, stage_one) = eq
            .inner
            .core
            .hvac
            .evaluate_biquadratic_with_flow(2, 20.0, 35.0, 1.0);
        assert!(
            (stage_one - 2.4).abs() < 1e-12,
            "stage 1 must use its own flow curve, got {stage_one}"
        );
    }

    /// A two-stage mini-split cooler runs its declared two-stage ladder with
    /// setpoint-based two-speed control.
    #[test]
    fn mshp_two_stage_typed_config_runs_two_speed_setpoint() {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.is_mini_split = true;
        typed.common.number_of_speeds = 2;
        typed.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedSetpoint);
        typed.common.stage_cooling_capacities_w = Some(vec![4_000.0, 8_000.0]);
        typed.common.stage_cooling_eirs = Some(vec![0.35, 0.33]);
        let cfg = EquipmentConfig::from_typed(
            "mshp_two_stage".to_string(),
            "MSHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env)
            .expect("a two-stage mini-split cooler initializes");
        assert_eq!(
            eq.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedSetpoint
        );
        assert_eq!(eq.inner.core.hvac.config.cooling_capacities_w.len(), 2);
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the two-stage cooler steps");
        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "two-speed cooling must remove heat, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// A declared two-stage mini-split cooler with only a rated capacity still
    /// builds the two-stage endpoint ladder when no stage table resolved.
    #[test]
    fn mshp_two_stage_without_stage_table_expands_to_two_stage_fallback() {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.is_mini_split = true;
        typed.common.number_of_speeds = 2;
        typed.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedSetpoint);
        typed.common.stage_cooling_capacities_w = None;
        typed.common.stage_cooling_eirs = None;
        let cfg = EquipmentConfig::from_typed(
            "mshp_two_stage_fallback".to_string(),
            "MSHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env)
            .expect("a two-stage mini-split without a stage table initializes");
        assert_eq!(
            eq.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedSetpoint
        );
        assert_eq!(
            eq.inner.core.hvac.config.cooling_capacities_w,
            vec![8_000.0 * 0.48889, 8_000.0 * 1.2],
            "the declared two-stage fallback keeps the downsampled endpoints"
        );
        assert_eq!(eq.inner.core.hvac.config.eir_by_stage.len(), 2);
        eq.inner.core.hvac.config.min_time_per_speed_s = 0.0;
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the two-stage fallback cooler steps");
        assert_eq!(eq.telemetry().get(tk::SPEED_INDEX), Some(1.0));
        assert!(ports.thermal[0].sensible_gain_w < 0.0);
    }

    /// A variable-speed mini-split cooler with only a rated capacity builds
    /// the symmetric four-stage fallback ladder from the shipped `MSHP Cooler`
    /// ratios (`0.48889 * rated` at stage 0 through `1.2 * rated` at stage 3).
    #[test]
    fn mshp_variable_speed_without_stage_table_expands_to_four_stage_fallback() {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.is_mini_split = true;
        typed.common.number_of_speeds = 4;
        typed.common.speed_control_mode = None;
        typed.common.stage_cooling_capacities_w = None;
        typed.common.stage_cooling_eirs = None;
        let cfg = EquipmentConfig::from_typed(
            "mshp_four_stage_fallback".to_string(),
            "MSHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env)
            .expect("a variable-speed mini-split without a stage table initializes");
        assert_eq!(
            eq.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal
        );
        assert_eq!(eq.inner.core.hvac.config.cooling_capacities_w.len(), 4);
        assert_eq!(
            eq.inner.core.hvac.config.cooling_capacities_w,
            vec![
                8_000.0 * 0.48889,
                8_000.0 * 0.66667,
                8_000.0 * 0.84444,
                8_000.0 * 1.2,
            ],
            "the variable-speed fallback keeps all four shipped MSHP cooling stage ratios"
        );
        assert_eq!(eq.inner.core.hvac.config.eir_by_stage.len(), 4);
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the four-stage fallback cooler steps");
        assert!(ports.thermal[0].sensible_gain_w < 0.0);
    }

    /// The MSHP class flag is authoritative over a typed config's
    /// serde-default `is_mini_split = false`: explicit stage tables, stage SHRs,
    /// and the generated four-stage fallback all derive from the class.
    #[test]
    fn mshp_cooler_class_flag_drives_stage_derivation_and_stage_shrs() {
        let env = cooling_env(28.0, 35.0);
        let mut zone_map = hares_types::ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                hares_types::ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");

        let mut explicit_typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        explicit_typed.common.is_mini_split = false;
        explicit_typed.common.stage_cooling_capacities_w = Some(vec![4_000.0, 8_000.0]);
        explicit_typed.common.stage_cooling_eirs = Some(vec![0.35, 0.33]);
        explicit_typed.stage_shrs = Some(vec![0.78, 0.72]);
        let mut explicit_cfg = EquipmentConfig::from_typed(
            "mshp_class_two_stage".to_string(),
            "MSHP Cooler".to_string(),
            explicit_typed,
        )
        .unwrap();
        explicit_cfg.zone_map = Some(zone_map.clone());

        // Exercise the registry-resolved MSHP Cooler constructor as well as the
        // direct wrapper below.
        let registry = EquipmentRegistry::new();
        let mut registered = registry
            .create("MSHP Cooler", explicit_cfg.clone())
            .expect("registry creates MSHP Cooler");
        registered
            .init(&explicit_cfg, &env)
            .expect("class-constructed MSHP Cooler accepts explicit stages with flag false");

        let mut explicit = HpCooler::mshp_cooler(explicit_cfg.clone());
        explicit
            .init(&explicit_cfg, &env)
            .expect("explicit two-stage class MSHP cooler initializes");
        assert_eq!(
            explicit.inner.core.hvac.config.cooling_capacities_w.len(),
            2
        );
        assert_eq!(
            explicit.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal
        );
        assert_eq!(explicit.inner.core.stage_shrs, vec![0.78, 0.72]);

        let mut fallback_typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        fallback_typed.common.is_mini_split = false;
        fallback_typed.common.stage_cooling_capacities_w = None;
        fallback_typed.common.stage_cooling_eirs = None;
        fallback_typed.stage_shrs = Some(vec![0.90, 0.85, 0.80, 0.75]);
        let mut fallback_cfg = EquipmentConfig::from_typed(
            "mshp_class_four_stage".to_string(),
            "MSHP Cooler".to_string(),
            fallback_typed,
        )
        .unwrap();
        fallback_cfg.zone_map = Some(zone_map);

        let mut fallback = HpCooler::mshp_cooler(fallback_cfg.clone());
        fallback
            .init(&fallback_cfg, &env)
            .expect("class-constructed no-table MSHP Cooler builds the four-stage fallback");
        assert_eq!(
            fallback.inner.core.hvac.config.cooling_capacities_w,
            vec![
                8_000.0 * 0.48889,
                8_000.0 * 0.66667,
                8_000.0 * 0.84444,
                8_000.0 * 1.2,
            ],
            "the fallback ladder must stay the four-stage mini-split ladder"
        );
        assert_eq!(
            fallback.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal
        );
        assert_eq!(
            fallback.inner.core.stage_shrs,
            vec![0.90, 0.85, 0.80, 0.75],
            "stage SHRs must match the generated four-stage fallback"
        );
    }

    /// A single-stage mini-split cooler stays single-speed without expanding
    /// to the generated four-stage ladder.
    #[test]
    fn mshp_single_stage_typed_config_stays_single_speed() {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.is_mini_split = true;
        typed.common.number_of_speeds = 1;
        typed.common.speed_control_mode = Some(SpeedControlMode::SingleSpeed);
        let cfg = EquipmentConfig::from_typed(
            "mshp_single_stage".to_string(),
            "MSHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env)
            .expect("a single-stage mini-split cooler initializes");
        assert_eq!(
            eq.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::SingleSpeed
        );
        assert_eq!(eq.inner.core.hvac.config.cooling_capacities_w.len(), 1);
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the single-stage cooler steps");
        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "single-speed cooling must remove heat, got {}",
            ports.thermal[0].sensible_gain_w
        );
    }

    /// MSHP cooler must use the canonical SI airflow ratio for mini-split cooling.
    #[test]
    fn mshp_cooler_uses_mini_split_cool_default_airflow_ratio() {
        let cfg = base_config();
        let eq = HpCooler::mshp_cooler(cfg);
        assert_eq!(
            eq.inner.core.hvac.config.equipment_type,
            crate::hvac::hvac_core::HvacEquipmentType::MiniSplitCool,
        );
        let expected = crate::hvac::hvac_core::AIRFLOW_MSHP_COOLING_M3_S_PER_W;
        assert!(
            (eq.inner.core.hvac.config.airflow_m3_s_per_w - expected).abs() < 1e-12,
            "MSHP cooler airflow mismatch, got {} m3/s/W",
            eq.inner.core.hvac.config.airflow_m3_s_per_w
        );
    }

    /// The declared fan power is the TOP stage's fan power, the same
    /// normalization the heater's init applies: OCHRE's fan power per unit
    /// flow divides by `rated_flow_rate = max(flow_rate_list)` with the
    /// per-stage flows derived from the per-stage capacities
    /// (HVAC.py:126-150), so a declared MSHP Cooler FanPowerWatts draws at
    /// the top stage. A declared raw-watt fan power that never reached the
    /// fan (a dead config field leaving the per-m3s default in place) is a
    /// silently dropped input.
    #[test]
    fn mshp_cooler_fan_power_normalizes_to_the_top_stage() {
        const FAN_POWER_W: f64 = 300.0;
        const AIRFLOW_M3_S_PER_W: f64 = 4.0e-5;

        let cfg = EquipmentConfig::from_typed(
            "mshp_cooler_fan_norm".to_string(),
            "MSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(10_000.0),
                    cooling_eir: Some(0.30),
                    stage_cooling_capacities_w: Some(vec![4_000.0, 6_000.0, 8_500.0, 12_000.0]),
                    stage_cooling_eirs: Some(vec![0.34, 0.32, 0.31, 0.30]),
                    number_of_speeds: 4,
                    is_mini_split: true,
                    fan_power_w: Some(FAN_POWER_W),
                    airflow_m3_s_per_w: Some(AIRFLOW_M3_S_PER_W),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        let e = cooling_env(30.0, 35.0);
        eq.init(&cfg, &e).unwrap();

        let top_cap_w = eq
            .inner
            .core
            .hvac
            .config
            .cooling_capacities_w
            .last()
            .copied()
            .unwrap();
        let fan_power_per_m3_s = eq.inner.core.hvac.config.fan_power_w_per_m3_s;
        let top_stage_fan_w = fan_power_per_m3_s * AIRFLOW_M3_S_PER_W * top_cap_w;
        assert!(
            (top_stage_fan_w - FAN_POWER_W).abs() < 1e-6,
            "top-stage fan power = {top_stage_fan_w} W, expected the declared {FAN_POWER_W} W"
        );
    }

    /// A fixed-speed ISO 16358-1 CSPF cooler's explicit `plf_cd` reaches the
    /// inner `AirConditioner` runtime through every heat-pump cooler mapping.
    #[test]
    fn heat_pump_coolers_honour_an_explicit_plf_cd() {
        for class in ["ASHP Cooler", "GSHP Cooler", "WSHP Cooler"] {
            let mut typed = base_config()
                .typed::<crate::HeatPumpCoolerConfig>()
                .expect("HeatPumpCoolerConfig");
            typed.common.plf_cd = Some(0.25);
            typed.common.enter_water_temp_c = Some(20.0);
            let cfg =
                EquipmentConfig::from_typed("HP Cooler".to_string(), class.to_string(), typed)
                    .unwrap();
            let env = cooling_env(26.0, 30.0);
            let cd = match class {
                "ASHP Cooler" => {
                    let mut eq = HpCooler::ashp_cooler(cfg.clone());
                    eq.init(&cfg, &env).unwrap();
                    eq.inner.core.hvac.runtime.plf_cooling_degradation_coeff
                }
                "GSHP Cooler" => {
                    let mut eq = GshpCooler::new(cfg.clone());
                    eq.init(&cfg, &env).unwrap();
                    eq.inner.core.hvac.runtime.plf_cooling_degradation_coeff
                }
                "WSHP Cooler" => {
                    let mut eq = WshpCooler::new(cfg.clone());
                    eq.init(&cfg, &env).unwrap();
                    eq.inner.core.hvac.runtime.plf_cooling_degradation_coeff
                }
                _ => unreachable!("the case list names every cooler wrapper"),
            };
            assert!(
                (cd - 0.25).abs() < 1e-9,
                "{class} must propagate plf_cd to the runtime, got {cd}"
            );
        }
    }

    /// With no scalar EIR, a multi-speed cooler's cycling degradation derives
    /// from the top stage's rating rather than Stage 0's. The resolved stage
    /// table alone cannot distinguish these fallbacks: both report the same
    /// top-stage EIR, while the mapped scalar also selects the PLF coefficient.
    #[test]
    fn omitted_scalar_eir_derives_cycling_degradation_from_the_top_stage() {
        for class in ["ASHP Cooler", "GSHP Cooler", "WSHP Cooler"] {
            let mut typed = base_config()
                .typed::<crate::HeatPumpCoolerConfig>()
                .expect("HeatPumpCoolerConfig");
            typed.common.cooling_capacity_w = None;
            typed.common.cooling_eir = None;
            typed.common.stage_cooling_capacities_w =
                Some(vec![6_000.0, 7_000.0, 8_000.0, 9_000.0]);
            typed.common.stage_cooling_eirs = Some(vec![0.30, 0.28, 0.26, 0.20]);
            typed.common.number_of_speeds = 4;
            typed.common.speed_control_mode = Some(SpeedControlMode::MultiSpeedInterpolated);
            typed.common.enter_water_temp_c = Some(20.0);
            let cfg =
                EquipmentConfig::from_typed("HP Cooler".to_string(), class.to_string(), typed)
                    .unwrap_or_else(|error| panic!("{class} four-stage config builds: {error}"));
            let env = cooling_env(26.0, 30.0);
            let cd = match class {
                "ASHP Cooler" => {
                    let mut eq = HpCooler::ashp_cooler(cfg.clone());
                    eq.init(&cfg, &env).unwrap();
                    eq.inner.core.hvac.runtime.plf_cooling_degradation_coeff
                }
                "GSHP Cooler" => {
                    let mut eq = GshpCooler::new(cfg.clone());
                    eq.init(&cfg, &env).unwrap();
                    eq.inner.core.hvac.runtime.plf_cooling_degradation_coeff
                }
                "WSHP Cooler" => {
                    let mut eq = WshpCooler::new(cfg.clone());
                    eq.init(&cfg, &env).unwrap();
                    eq.inner.core.hvac.runtime.plf_cooling_degradation_coeff
                }
                _ => unreachable!("the case list names every cooler wrapper"),
            };
            assert!(
                (cd - 0.07).abs() < 1e-12,
                "{class} must derive PLF Cd 0.07 from the top stage's SEER 17.06, \
                 not Stage 0's SEER 11.37 and Cd 0.20; got {cd}"
            );
        }
    }

    /// Zone between heating and cooling setpoints -- deadband -- no electrical
    /// draw and no thermal load.
    #[test]
    fn cooler_in_deadband_produces_zero_output() {
        let cfg = base_config();
        let mut eq = HpCooler::ashp_cooler(cfg.clone());
        // Zone at 21 C, well inside the 18–24 C deadband
        let env = cooling_env(21.0, 25.0);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // Outdoor temp is above crankcase heater threshold (12.8 C), so no
        // crankcase draw either. Expect exactly zero electrical and thermal.
        assert_eq!(
            ports.thermal[0].sensible_gain_w, 0.0,
            "deadband: expected zero thermal output"
        );
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "deadband: expected zero electrical draw"
        );
    }

    /// Control signal application: sending a ThermalSetpoint signal must be
    /// accepted (capability gate passes) and must not error.
    #[test]
    fn apply_control_accepts_thermal_setpoint_signal() {
        let cfg = base_config();
        let mut eq = HpCooler::ashp_cooler(cfg);
        let signal = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(25.0),
            deadband_c: None,
        };
        eq.apply_control(&signal)
            .expect("ThermalSetpoint should be accepted by HpCooler");
    }

    #[test]
    fn hp_cooler_declares_wrapped_air_conditioner_control_capabilities() {
        let cfg = base_config();
        let eq = HpCooler::ashp_cooler(cfg);
        let caps = eq.descriptor().control_capabilities;

        assert!(caps.contains(ControlCapabilities::THERMAL_SETPOINT));
        assert!(caps.contains(ControlCapabilities::THERMAL_SETPOINT_DELTA));
        assert!(caps.contains(ControlCapabilities::DUTY_CYCLE));
        assert!(caps.contains(ControlCapabilities::LOAD_FRACTION));
        assert!(caps.contains(ControlCapabilities::POWER_LIMIT));
        assert!(caps.contains(ControlCapabilities::MODE_OVERRIDE));
        assert!(caps.contains(ControlCapabilities::DEMAND_RESPONSE));
        assert!(caps.contains(ControlCapabilities::IDEAL_CAPACITY));
    }

    /// OCHRE parity: cooler must be OFF at initialization when zone_temp == cooling_setpoint.
    ///
    /// OCHRE HVAC.py: turn_on = setpoint + deadband * (1 - offset) = 24.4 + 1.0 * 0.8 = 25.2
    /// With zone_temp = 24.4 <= 25.2, OCHRE stays OFF (mode_prev = "Off", neither
    /// turn-on nor turn-off condition fires → keeps current "Off" mode).
    /// HARES must match: thermostat stays in Deadband, no electrical draw, no cooling.
    #[test]
    fn cooler_off_when_zone_temp_at_setpoint_at_init() {
        let cfg = typed_config(
            serde_json::json!({
                "zone_id": 1,
                "cooling_capacity_w": 8_000.0,
                "cooling_eir": 0.33,
                "number_of_speeds": 1,
                "is_mini_split": false
            }),
            "ASHP Cooler",
        );

        // Zone at exactly the cooling setpoint (24.4°C).
        // turn_on = 24.4 + 1.0 * (1 - 0.2) = 25.2 → zone NOT above threshold → cooler must be OFF.
        let env = cooling_env(24.4, 35.0);

        let mut eq = HpCooler::ashp_cooler(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.4),
            deadband_c: None,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            ports.thermal[0].sensible_gain_w, 0.0,
            "cooler must produce zero thermal output when zone_temp (24.4°C) == cooling_setpoint; \
             OCHRE turn-on threshold = 25.2°C -- got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "cooler must draw 0 kW when zone_temp (24.4°C) <= turn-on threshold (25.2°C); \
             got {:.6} kW",
            ports.electrical.net_active_w()
        );
    }

    /// A directly constructed cooler has no crankcase draw before init: the
    /// paired heater owns the physical compressor's crankcase load.
    #[test]
    fn mshp_cooler_without_init_draws_no_crankcase_default() {
        let cfg = base_config();
        let mut eq = HpCooler::mshp_cooler(cfg);

        let env = cooling_env(21.0, 5.0);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "a direct cooler without explicit crankcase watts must draw no standby power"
        );
        assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(0.0));
    }

    #[test]
    fn typed_minisplit_overrides_to_four_speeds() {
        let cfg = typed_config(
            serde_json::json!({
                "zone_id": 1,
                "cooling_capacity_w": 8000.0,
                "cooling_eir": 16.0,
                "number_of_speeds": 1,
                "is_mini_split": true
            }),
            "MSHP Cooler",
        );
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env).unwrap();

        assert_eq!(
            eq.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal
        );
        assert_eq!(
            eq.inner.core.hvac.runtime.startup.c_d, 0.0,
            "typed mini-split cooling must derive zero startup Cd"
        );
    }

    #[test]
    fn typed_stage_shrs_are_propagated_for_heat_pump_cooling() {
        let cfg = typed_config(
            serde_json::json!({
                "zone_id": 1,
                "cooling_capacity_w": 8000.0,
                "cooling_eir": 16.0,
                "stage_shrs": [0.81]
            }),
            "ASHP Cooler",
        );
        let mut eq = HpCooler::ashp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env).unwrap();

        assert_eq!(eq.inner.core.stage_shrs, vec![0.81]);
    }

    #[test]
    fn minisplit_cooling_delivers_fractional_runtime_from_solver_request() {
        let cfg = typed_config(
            serde_json::json!({
                "zone_id": 1,
                "cooling_capacity_w": 8000.0,
                "cooling_eir": 16.0,
                "number_of_speeds": 1,
                "is_mini_split": true,
                "hysteresis_c": hares_types::MIN_THERMOSTAT_BAND_C
            }),
            "MSHP Cooler",
        );
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        let env = cooling_env(24.1, 35.0);
        eq.init(&cfg, &env).unwrap();
        assert_eq!(
            eq.inner.core.hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal
        );
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -2_000.0,
            degraded: false,
        })
        .unwrap();

        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(f64::NAN);
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap_or(f64::NAN);
        assert!(
            plr > 0.0 && plr < 1.0,
            "a solved request below the mini-split's top stage must give fractional PLR, got plr={plr}"
        );
        assert!(
            rtf > 0.0 && rtf <= 1.0,
            "the fractional PLR must produce a fractional runtime fraction, got rtf={rtf}"
        );
        let served_sensible_w = ports.thermal[0].sensible_gain_w;
        assert!(
            (served_sensible_w + 2_000.0).abs() < 1e-6,
            "served sensible delivery must close on the -2000 W request, got {served_sensible_w}"
        );
    }

    /// With a 0.5 cooling load fraction every extensive surface the MSHP
    /// cooler writes is halved relative to 1.0, so the served cooling matches
    /// the served meter (First-Law conservation), and the intensive COP is
    /// unchanged.
    #[test]
    fn mshp_cooler_delivers_full_nameplate_at_partial_fraction() {
        let config_for = |fraction: f64| {
            EquipmentConfig::from_typed(
                "mshp_fraction".to_string(),
                "MSHP Cooler".to_string(),
                crate::HeatPumpCoolerConfig {
                    common: crate::HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        cooling_capacity_w: Some(8_000.0),
                        cooling_eir: Some(0.33),
                        number_of_speeds: 1,
                        is_mini_split: true,
                        fraction_cooling_load_served: Some(fraction),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let env = cooling_env(28.0, 35.0);

        let run = |fraction: f64| {
            let cfg = config_for(fraction);
            let mut eq = HpCooler::mshp_cooler(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: None,
            })
            .unwrap();
            eq.update_control(&env);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            (
                ports.electrical.net_active_w(),
                ports.thermal[0].sensible_gain_w,
                ports.thermal[0].latent_gain_w,
                eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0),
            )
        };

        let (electric_full, sensible_full, latent_full, compressor_full) = run(1.0);
        let (electric_half, sensible_half, latent_half, compressor_half) = run(0.5);

        assert!(
            sensible_full < -1.0 && latent_full < -1.0,
            "the MSHP cooler at fraction 1.0 must deliver sensible and latent cooling, \
             got sensible={sensible_full:.1} W, latent={latent_full:.1} W"
        );
        assert!(compressor_full > 0.0, "the compressor sub-meter is active");
        for (name, full, half) in [
            ("meter", electric_full, electric_half),
            ("compressor sub-meter", compressor_full, compressor_half),
            ("sensible zone delivery", sensible_full, sensible_half),
            ("latent zone delivery", latent_full, latent_half),
        ] {
            assert!(
                (half - full).abs() < 1e-6,
                "load fraction 0.5 must not scale the MSHP cooler {name}: \
                 full={full}, half={half}"
            );
        }
    }

    /// A ducted ideal request reaches the shared cooling core through the
    /// production registry and the ASHP cooler's config mapping.
    #[test]
    fn ducted_ideal_cooling_reaches_ashp_cooler_wrapper() {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.duct = crate::DuctConfig {
            dse_cool: Some(0.8),
            duct_zone_id: Some(2),
            ..Default::default()
        };
        typed.common.fan_power_w = Some(0.0);
        typed.common.capacity_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        typed.common.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        let cfg = EquipmentConfig::from_typed(
            "ducted HP cooler".to_string(),
            "ASHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut env = cooling_env(26.0, 35.0);
        env.time_res = ChronoDuration::seconds(900);
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Cooler", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -4_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let coil_w = eq
            .telemetry()
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .unwrap_or(0.0)
            + eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap_or(0.0);
        let served_w = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0)
            + eq.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0);
        let zone_sensible_w = ports
            .thermal
            .iter()
            .find(|thermal| thermal.zone == ZoneId(1))
            .map(|thermal| thermal.sensible_gain_w)
            .unwrap_or(f64::NAN);
        assert!(
            (zone_sensible_w - (-4_000.0)).abs() < 1e-6,
            "the served zone must receive the solved -4000 W net sensible, got {zone_sensible_w} W"
        );
        assert!(
            coil_w > 5_000.0,
            "sub-unity SHR must need more than the 5000 W pre-DSE net sensible coil capacity, got {coil_w} W"
        );
        assert!(
            (served_w - coil_w * 0.8).abs() < 1e-6,
            "the wrapper must preserve the duct mapping: served coil cooling must be 0.8x the pre-DSE coil, got {served_w} W vs {coil_w} W"
        );
    }

    /// The heat-pump cooler config at `sf`, for the conservation sweep.
    fn heat_pump_cooler_at(class: &str, sf: f64) -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            class.to_string(),
            class.to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    fraction_cooling_load_served: Some(sf),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        cfg.zone_capacitance_j_per_k = 7_200_000.0;
        cfg
    }

    /// A positive declared fraction delivers the full nameplate on every
    /// extensive surface a heat-pump cooler step writes, and the intensive COP
    /// stays invariant. The sweep covers the air-source, ground-source and
    /// water-source coolers; the GSHP borehole balance is verified separately
    /// by `gshp_cooler_step_records_rejection_across_checkpoint_restore`.
    #[test]
    fn heat_pump_cooling_served_extensives_ignore_space_fraction() {
        let registry = EquipmentRegistry::new();
        let environment = cooling_env(28.0, 35.0);
        let fixtures: [(&'static str, &'static [&'static str]); 3] = [
            ("ASHP Cooler", &["FAN_KW", "FAN_HEAT_W"]),
            ("GSHP Cooler", &["PUMP_POWER_KW", "FAN_KW", "FAN_HEAT_W"]),
            ("WSHP Cooler", &["PUMP_POWER_KW", "FAN_KW", "FAN_HEAT_W"]),
        ];
        for (class, must_be_nonzero) in fixtures {
            let config_for = |sf: f64| heat_pump_cooler_at(class, sf);
            let reference_cfg = config_for(1.0);
            let mut reference_eq = registry.create(class, reference_cfg.clone()).unwrap();
            reference_eq.init(&reference_cfg, &environment).unwrap();
            let reference = sample_cooling_step(reference_eq.as_mut(), &environment);
            for ch in must_be_nonzero {
                assert!(
                    crate::hvac::cooling_conservation::channel(&reference, ch).abs() > 1e-6,
                    "{class}: the full-fraction reference must exercise {ch} \
                     so its invariance is not vacuous"
                );
            }
            for sf in [0.0, 0.2, 0.4, 0.6] {
                let cfg = config_for(sf);
                let mut eq = registry.create(class, cfg.clone()).unwrap();
                eq.init(&cfg, &environment).unwrap();
                let sample = sample_cooling_step(eq.as_mut(), &environment);
                assert_cooling_delivers_full_nameplate(&reference, &sample, sf, class);
            }
        }
    }

    // -------------------------------------------------------------------
    // GSHP cooler regression tests
    // -------------------------------------------------------------------

    /// After `init()`, GSHP cooler must have crankcase heater disabled:
    /// crankcase_rated_w == 0.0, crankcase_threshold_c == NEG_INFINITY.
    /// The compressor is indoors; no crankcase heater is needed.
    /// Regression test for the finding where crankcase overrides were placed
    /// before `inner.init()` and overwritten by `AirConditioner::init_from_typed`.
    /// Checkpoint restore contract (the outer-field rebuild face): the GSHP
    /// cooler's `load_state` delegates to the inner AirConditioner, but the
    /// unit publishes its own `core_output` (pump-folded in step) — so the
    /// restore must rebuild the outer field from the inner's restored,
    /// contract-valid output. Pre-fix it kept the construction default
    /// (all fields `None`) — a presence-rule violation for every declared
    /// capability. The WSHP cooler shares the delegation and is exercised
    /// by the same contract through the workspace suite.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = EquipmentConfig::from_typed(
            "gshp_cooler".to_string(),
            "GSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq = GshpCooler::new(cfg.clone());
        let env = cooling_env(21.0, 10.0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = GshpCooler::new(cfg);
        restored
            .init(
                &EquipmentConfig::from_typed(
                    "gshp_cooler".to_string(),
                    "GSHP Cooler".to_string(),
                    crate::HeatPumpCoolerConfig {
                        reject_unknown_keys: crate::RejectUnknownKeys,
                        common: crate::HeatPumpCommonConfig {
                            design_airflow_m3_s: None,
                            plf_cd: None,
                            speed_control_mode: None,
                            zone_id: Some(1),
                            cooling_capacity_w: Some(8_000.0),
                            cooling_eir: Some(0.33),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .unwrap(),
                &env,
            )
            .unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a GSHP cooler checkpoint must restore a contract-valid output");
    }

    /// The WSHP cooler shares the GSHP's delegation mechanism (inner
    /// restore + outer-field rebuild) and is gated separately: its
    /// construction path runs through the WSHP config conversion inside
    /// `init`, not the plain cooler config. A cooling step after restoring
    /// a never-cooled checkpoint must also refresh the warm inner caches.
    #[test]
    fn wshp_restore_then_step_matches_the_continuous_reference() {
        let make_source = || {
            EquipmentConfig::from_typed(
                "wshp_cooler".to_string(),
                "WSHP Cooler".to_string(),
                crate::HeatPumpCoolerConfig {
                    common: crate::HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        cooling_capacity_w: Some(8_000.0),
                        cooling_eir: Some(0.33),
                        enter_water_temp_c: Some(20.0),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let cfg = make_source();
        let mut eq = WshpCooler::new(cfg.clone());
        let env = cooling_env(21.0, 10.0);
        eq.init(&cfg, &env).unwrap();
        eq.update_control(&env);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = WshpCooler::new(make_source());
        restored.init(&make_source(), &env).unwrap();

        // Warm every inner cache and register SHR before restoring a source
        // whose schema omits SHR. The reference keeps its original schema.
        let cool_env = cooling_env(28.0, 20.0);
        restored.update_control(&cool_env);
        let mut warm_ports = PortSlots::from_declarations(restored.ports());
        restored
            .step(&cool_env, Duration::from_secs(60), &mut warm_ports)
            .unwrap();
        assert!(restored.telemetry().contains_key(tk::SHR));
        restored.load_state(&state).unwrap();
        assert!(!restored.telemetry().contains_key(tk::SHR));

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a WSHP cooler checkpoint must restore a contract-valid output");

        eq.update_control(&cool_env);
        restored.update_control(&cool_env);
        let mut reference_ports = PortSlots::from_declarations(eq.ports());
        let mut restored_ports = PortSlots::from_declarations(restored.ports());
        eq.step(&cool_env, Duration::from_secs(60), &mut reference_ports)
            .unwrap();
        restored
            .step(&cool_env, Duration::from_secs(60), &mut restored_ports)
            .unwrap();

        assert!(
            restored
                .telemetry()
                .get(tk::PUMP_POWER_KW)
                .is_some_and(|w| w > 0.0),
            "fixture: the post-restore cooling step must run the pump"
        );
        assert!(
            restored.telemetry().get(tk::ELECTRIC_KW).unwrap()
                > restored.telemetry().get(tk::PUMP_POWER_KW).unwrap(),
            "fixture: total power must include more than the pump alone"
        );
        // The checkpoint carries the source's startup timer-reset count, so
        // the restored unit's warm-up start does not leak into the resumed
        // trajectory: compare every state-determined channel by its exact
        // float bits.
        #[cfg(feature = "observe")]
        assert_eq!(
            restored.telemetry().get(tk::STARTUP_TIMER_RESET_COUNT),
            eq.telemetry().get(tk::STARTUP_TIMER_RESET_COUNT)
        );
        let mut restored_values: std::collections::BTreeMap<&str, u64> = restored
            .telemetry()
            .iter()
            .map(|(key, value)| (key, value.to_bits()))
            .collect();
        let mut reference_values: std::collections::BTreeMap<&str, u64> = eq
            .telemetry()
            .iter()
            .map(|(key, value)| (key, value.to_bits()))
            .collect();
        restored_values.remove(tk::STARTUP_TIMER_RESET_COUNT);
        reference_values.remove(tk::STARTUP_TIMER_RESET_COUNT);
        assert_eq!(restored_values, reference_values);
        assert_eq!(restored.core_output(), eq.core_output());
        assert_eq!(restored_ports, reference_ports);
    }

    #[test]
    fn gshp_cooler_crankcase_disabled_after_init() {
        let cfg = EquipmentConfig::from_typed(
            "gshp_cooler".to_string(),
            "GSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq = GshpCooler::new(cfg.clone());
        let env = cooling_env(21.0, 10.0);
        eq.init(&cfg, &env).unwrap();

        assert_eq!(
            eq.inner.core.crankcase_rated_w, 0.0,
            "GSHP crankcase rated kW must be 0.0 after init (compressor indoors), \
             got {} kW",
            eq.inner.core.crankcase_rated_w
        );
        assert_eq!(
            eq.inner.core.crankcase_threshold_c,
            f64::NEG_INFINITY,
            "GSHP crankcase threshold must be NEG_INFINITY after init (never active), \
             got {} °C",
            eq.inner.core.crankcase_threshold_c
        );
    }

    /// GSHP cooler in deadband with OAT below central-AC crankcase threshold
    /// (12.8 °C) must draw zero electrical power — the crankcase heater
    /// should never fire for indoor-compressor equipment.
    #[test]
    fn gshp_cooler_no_crankcase_power_at_cold_ambient() {
        let cfg = EquipmentConfig::from_typed(
            "gshp_cooler".to_string(),
            "GSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq = GshpCooler::new(cfg.clone());
        // Zone in deadband (21 °C, between default heating=20 °C / cooling=24 °C),
        // outdoor at 5 °C — below central-AC crankcase threshold of 12.8 °C.
        let env = cooling_env(21.0, 5.0);
        eq.init(&cfg, &env).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "GSHP crankcase must be inactive at 5 °C OAT (threshold NEG_INFINITY); \
             central-AC default (12.8 °C) would produce 0.05 kW — got {}",
            ports.electrical.net_active_w()
        );
    }

    /// Borehole parameters wired through `HeatPumpCommonConfig` must reach
    /// `BoreholeGFunctionModel` and influence `compute_entering_water_temp`.
    /// Deeper boreholes (120 m vs default 60 m) halve the per-unit-length
    /// heat injection rate, yielding a lower entering water temperature in
    /// cooling mode. This test covers the full wiring chain:
    /// `HeatPumpCommonConfig` → `init` → `BoreholeConfig` →
    /// `BoreholeGFunctionModel`.
    #[test]
    fn gshp_cooler_borehole_depth_reaches_ewt() {
        let env = cooling_env(26.0, 10.0);

        // Default borehole depth (60 m from BoreholeConfig::default()).
        let cfg_default = EquipmentConfig::from_typed(
            "gshp_default".to_string(),
            "GSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq_default = GshpCooler::new(cfg_default.clone());
        eq_default.init(&cfg_default, &env).unwrap();

        // Custom borehole depth (120 m).
        let cfg_deep = EquipmentConfig::from_typed(
            "gshp_deep".to_string(),
            "GSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    borehole_depth_m: Some(120.0),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq_deep = GshpCooler::new(cfg_deep.clone());
        eq_deep.init(&cfg_deep, &env).unwrap();

        // Record identical heat injection (5 kW for 1 h) in both models.
        // Cooling mode injects heat INTO the ground: positive Q per Eskilson.
        let heat_rate_w = 5_000.0;
        let dt_s = 3600.0;
        eq_default
            .inner
            .core
            .source_temp
            .record_source_heat_rate(heat_rate_w, dt_s);
        eq_deep
            .inner
            .core
            .source_temp
            .record_source_heat_rate(heat_rate_w, dt_s);

        // q_per_unit = Q / H / N — deeper borehole has half the per-unit-
        // length heat rate, so the resistive temperature rise is smaller and
        // the entering water temperature is lower.
        let ewt_default = eq_default.inner.core.source_temp.compute(&env);
        let ewt_deep = eq_deep.inner.core.source_temp.compute(&env);
        assert!(
            ewt_deep < ewt_default,
            "deeper borehole (120 m) should yield lower entering water temperature \
             in cooling mode than default (60 m); got deep={ewt_deep:.3}, default={ewt_default:.3}"
        );
    }

    /// Real GSHP cooling wiring: stepping a production-constructed `GshpCooler`
    /// under a cooling call must route the step's heat rejection through
    /// `SourceTemperature::BoreholeGFunction` so that subsequent entering
    /// water temperatures rise, and stay finite, across enough steps to
    /// exercise `AggregatedLoadHistory` coalescing. Restoring a never-cooled
    /// checkpoint after the first step also invalidates the warm coil-read
    /// caches without losing the ground model's history.
    #[test]
    fn gshp_cooler_step_records_rejection_across_checkpoint_restore() {
        let cfg = EquipmentConfig::from_typed(
            "gshp_wiring".to_string(),
            "GSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    // Partial space service: the borehole balance is the
                    // served coil cooling plus the served compressor draw.
                    fraction_cooling_load_served: Some(0.5),
                    // Four boreholes keep the per-borehole rejection rate
                    // moderate, so the unit keeps running across all steps
                    // instead of collapsing its output against an oversized
                    // single-borehole temperature swing.
                    number_of_boreholes: Some(4),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        // Zone well above the default cooling setpoint so the thermostat
        // issues a cooling call. Off-nominal voltage and partial space service
        // check that the ground load uses the served coil cooling plus the
        // served voltage-scaled compressor draw, not a gross pre-service draw.
        let mut env = cooling_env(28.0, 35.0);
        env.grid.voltage_pu = 0.9;
        let mut eq = GshpCooler::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        assert_eq!(eq.inner.core.hvac.config.space_fraction, 0.5);
        let reference = hares_physics::borehole::BoreholeGFunctionModel::new(
            hares_physics::borehole::BoreholeConfig {
                number_of_boreholes: 4,
                ..Default::default()
            },
        );
        let never_cooled = eq.save_state().unwrap();

        // With no recorded history the entering water temperature is the
        // undisturbed far-field ground temperature.
        let ewt_baseline = eq.inner.core.source_temp.compute(&env);
        assert!(ewt_baseline.is_finite());

        eq.update_control(&env);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // More steps than the history's MAX_BLOCKS_PER_LEVEL (8), so the
        // recorded load is exercised through block coalescing, not just the
        // verbatim level-0 blocks.
        for step_number in 1..=10 {
            if step_number == 2 {
                eq.load_state(&never_cooled).unwrap();
                assert!(!eq.telemetry().contains_key(tk::SHR));
                eq.update_control(&env);
            }
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            let tel = eq.telemetry();
            let coil_sens_w = tel.get(tk::COIL_SENSIBLE_COOLING_W).unwrap_or(0.0);
            let coil_lat_w = tel.get(tk::COIL_LATENT_COOLING_W).unwrap_or(0.0);
            let compressor_w = tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0);
            // Telemetry is rewritten every step, so this proves the unit ran
            // on THIS step; the port accumulators only ever grow.
            assert!(
                coil_sens_w > 0.0,
                "GSHP cooler must reject coil heat on step {step_number}; without a \
                 cooling call the borehole would never see a load"
            );
            let ewt = eq.inner.core.source_temp.compute(&env);
            let expected_heat_w = coil_sens_w + coil_lat_w + compressor_w;
            reference.record_heat_rate(expected_heat_w, 900.0);
            let expected_ewt = reference.compute_entering_water_temp(&env);
            assert!(
                (ewt - expected_ewt).abs() < 1e-9,
                "step {step_number} must record coil heat plus actual compressor power: \
                 got {ewt:.12} degrees C, energy-balance reference {expected_ewt:.12}"
            );
            assert!(
                ewt.is_finite(),
                "entering water temperature must stay finite after step {step_number}"
            );
            assert!(
                ewt > ewt_baseline,
                "entering water temperature must sit above the undisturbed far-field \
                 baseline ({ewt_baseline:.3} degrees C) after step {step_number} records heat \
                 rejection; got {ewt:.3}"
            );
            // A ground loop circulates water: above 100 C it boils, so a heat
            // rate grossly overstated against the model's own load pushes the
            // computed entering water temperature past this bound.
            assert!(
                ewt < 100.0,
                "entering water temperature {ewt:.3} degrees C after step {step_number} exceeds \
                 the boiling point of water; the recorded heat rejection is not \
                 physically consistent"
            );
        }
    }

    /// The GSHP cooler's borehole heat rejection does not scale with the
    /// declared load fraction: one step's entering-water perturbation from the
    /// undisturbed far-field temperature is proportional to the recorded heat
    /// rate, so a positive fraction's perturbation matches the full-fraction
    /// one and a zero fraction rejects no heat.
    #[test]
    fn gshp_cooler_borehole_heat_rejection_ignores_space_fraction() {
        let env = cooling_env(28.0, 35.0);
        let run = |sf: f64| {
            let cfg = EquipmentConfig::from_typed(
                "gshp_fraction".to_string(),
                "GSHP Cooler".to_string(),
                crate::HeatPumpCoolerConfig {
                    common: crate::HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        zone_id: Some(1),
                        cooling_capacity_w: Some(8_000.0),
                        cooling_eir: Some(0.33),
                        fraction_cooling_load_served: Some(sf),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
            let mut eq = GshpCooler::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            // The undisturbed far-field temperature before any recorded load.
            let far_field = eq.inner.core.source_temp.compute(&env);
            eq.update_control(&env);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            (far_field, eq.inner.core.source_temp.compute(&env))
        };

        let (far_field, after_full) = run(1.0);
        let perturbation_full = after_full - far_field;
        assert!(
            perturbation_full > 0.0,
            "the full-fraction GSHP step must reject heat to the ground"
        );
        for sf in [0.2, 0.4, 0.6] {
            let (far_field, after) = run(sf);
            let perturbation = after - far_field;
            assert!(
                (perturbation - perturbation_full).abs() <= 1e-9 * perturbation_full.abs().max(1.0),
                "sf={sf}: the borehole heat rejection must not scale with space_fraction \
                 (full perturbation={perturbation_full}, got={perturbation})"
            );
        }
        let (far_field, after_zero) = run(0.0);
        assert_eq!(
            after_zero, far_field,
            "a zero fraction must reject no heat to the ground"
        );
    }

    #[test]
    fn gshp_cooler_partial_bus_availability_composes_without_space_fraction_scaling() {
        let sf = 0.4;
        let avail = 0.5;
        // The declared fraction no longer scales the served surface, so the
        // partial-availability factor is the availability alone.
        let combined = avail;
        let run = |fraction: f64, energized_fraction: f64| {
            let mut state = cooling_env(28.0, 35.0);
            if energized_fraction < 1.0 {
                state.grid.voltage_pu = 0.0;
                state.grid.island_bus_voltage_pu = Some(1.0);
                state.grid.main_energized_fraction = energized_fraction;
            }
            let cfg = EquipmentConfig::from_typed(
                "gshp_avail_sf".to_string(),
                "GSHP Cooler".to_string(),
                crate::HeatPumpCoolerConfig {
                    common: crate::HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        zone_id: Some(1),
                        cooling_capacity_w: Some(8_000.0),
                        cooling_eir: Some(0.33),
                        fraction_cooling_load_served: Some(fraction),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
            let mut eq = GshpCooler::new(cfg.clone());
            eq.init(&cfg, &state).unwrap();
            let far_field = eq.inner.core.source_temp.compute(&state);
            assert_eq!(eq.update_control(&state), OperatingMode::Cooling);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&state, Duration::from_secs(60), &mut ports)
                .unwrap();
            let perturbation = eq.inner.core.source_temp.compute(&state) - far_field;
            (eq, ports, perturbation)
        };

        let (base_eq, base_ports, base_pert) = run(1.0, 1.0);
        let (_sf_eq, sf_ports, _sf_pert) = run(sf, 1.0);
        let (both_eq, both_ports, both_pert) = run(sf, avail);

        assert!(base_pert > 0.0);
        assert!(
            (both_pert - base_pert * combined).abs() <= 1e-9 * base_pert.abs().max(1.0),
            "borehole perturbation must scale by availability ({combined}): base {base_pert}, both {both_pert}"
        );
        assert!(
            (both_ports.electrical.load_power_w - base_ports.electrical.load_power_w * combined)
                .abs()
                < 1e-9 * base_ports.electrical.load_power_w,
            "total GSHP electrical load (compressor + fan + pump) must scale by availability"
        );
        assert!(
            (both_ports.electrical.load_power_w + both_ports.electrical.switchover_unserved_w
                - sf_ports.electrical.load_power_w)
                .abs()
                < 1e-9 * sf_ports.electrical.load_power_w,
            "served + switchover_unserved must close against the full-step draw"
        );
        let base_pump = base_eq.telemetry().get(tk::PUMP_POWER_KW).unwrap();
        let both_pump = both_eq.telemetry().get(tk::PUMP_POWER_KW).unwrap();
        assert!(base_pump > 0.0);
        assert!(
            (both_pump - base_pump * combined).abs() < 1e-9 * base_pump,
            "pump power must scale by availability"
        );
    }

    /// D2ACooler (ASHP/air-air cooler) must apply ThermalSetpointDelta by
    /// adjusting the runtime setpoint via the catch-all → HvacEquipment path.
    #[test]
    fn hp_cooler_thermal_setpoint_delta_adjusts_cooling_setpoint() {
        let cfg = base_config();
        let mut eq = HpCooler::ashp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env).unwrap();

        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(ControlCapabilities::THERMAL_SETPOINT_DELTA),
            "HpCooler must declare THERMAL_SETPOINT_DELTA capability"
        );

        let baseline = eq.inner.core.hvac.effective_setpoints();

        // Dispatch ThermalSetpointDelta: raise cooling setpoint by 0.5 °C.
        eq.apply_control(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: None,
            cooling_delta_c: Some(0.5),
        })
        .unwrap();

        let adjusted = eq.inner.core.hvac.effective_setpoints();
        let expected_cooling = baseline.cooling_c + 0.5;
        assert!(
            (adjusted.cooling_c - expected_cooling).abs() < 1e-9,
            "cooling setpoint must increase by 0.5 °C: baseline={}, expected={}, got={}",
            baseline.cooling_c,
            expected_cooling,
            adjusted.cooling_c,
        );
        // Heating setpoint unchanged — delta only specified for cooling.
        assert_eq!(
            adjusted.heating_c, baseline.heating_c,
            "heating setpoint must not change when only cooling_delta_c is specified"
        );
    }

    /// GshpCooler must apply ThermalSetpointDelta by adjusting the runtime
    /// setpoint via the catch-all → HvacEquipment path.
    #[test]
    fn gshp_cooler_thermal_setpoint_delta_adjusts_cooling_setpoint() {
        use crate::{HeatPumpCommonConfig, HeatPumpCoolerConfig};

        let cfg = EquipmentConfig::from_typed(
            "GSHP Cooler Test".to_string(),
            "GSHP Cooler".to_string(),
            HeatPumpCoolerConfig {
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq = GshpCooler::new(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env).unwrap();

        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(ControlCapabilities::THERMAL_SETPOINT_DELTA),
            "GshpCooler must declare THERMAL_SETPOINT_DELTA capability"
        );

        let baseline = eq.inner.core.hvac.effective_setpoints();

        // Dispatch ThermalSetpointDelta: raise cooling setpoint by 0.5 °C.
        eq.apply_control(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: None,
            cooling_delta_c: Some(0.5),
        })
        .unwrap();

        let adjusted = eq.inner.core.hvac.effective_setpoints();
        let expected_cooling = baseline.cooling_c + 0.5;
        assert!(
            (adjusted.cooling_c - expected_cooling).abs() < 1e-9,
            "cooling setpoint must increase by 0.5 °C: baseline={}, expected={}, got={}",
            baseline.cooling_c,
            expected_cooling,
            adjusted.cooling_c,
        );
        // Heating setpoint unchanged — delta only specified for cooling.
        assert_eq!(
            adjusted.heating_c, baseline.heating_c,
            "heating setpoint must not change when only cooling_delta_c is specified"
        );
    }

    /// ASHP cooler uses the configured `min_oat_cooling_c` default (10.0 °C)
    /// rather than the standalone AC default (-25 °C). Verified by supplying OAT
    /// at 5 °C (below the 10 °C threshold) and asserting the cooler locks out:
    /// a standalone AC default (-25 °C) would permit cooling, but the HP default
    /// (10 °C) blocks it.
    #[test]
    fn ashp_cooler_uses_hp_cooling_lockout_default() {
        use crate::{HeatPumpCommonConfig, HeatPumpCoolerConfig};

        let typed_hp = EquipmentConfig::from_typed(
            "test".to_string(),
            "ASHP Cooler".to_string(),
            HeatPumpCoolerConfig {
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut cooler = HpCooler::ashp_cooler(typed_hp.clone());
        // Init with a warm env so the cooler's internals are fully set up.
        cooler.init(&typed_hp, &cooling_env(28.0, 35.0)).unwrap();

        // 5 °C is above the standalone AC default (-25 °C) but below the
        // HP cooling lockout default (10.0 °C). The HP default should lock
        // out the compressor.
        // ASHRAE 90.1-2022 §6.5.1.4: economizer changeover occurs at ~10 °C.
        let env_cold = cooling_env(28.0, 5.0);
        let mode = cooler.update_control(&env_cold);
        assert_eq!(
            mode,
            super::OperatingMode::Off,
            "ASHP cooler must lock out at 5 °C OAT (HP default 10.0 °C cooling lockout)",
        );
    }

    /// When OAT is above the configured `min_oat_cooling_c`, the HP cooler
    /// operates normally (Cooling mode).
    #[test]
    fn ashp_cooler_cools_when_oat_above_min_cooling_lockout() {
        use crate::{HeatPumpCommonConfig, HeatPumpCoolerConfig};

        let typed_hp = EquipmentConfig::from_typed(
            "test".to_string(),
            "ASHP Cooler".to_string(),
            HeatPumpCoolerConfig {
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut cooler = HpCooler::ashp_cooler(typed_hp.clone());
        // Init with a warm env.
        cooler.init(&typed_hp, &cooling_env(28.0, 35.0)).unwrap();

        // Zone at 28 °C (above 24 °C cooling setpoint), OAT at 20 °C (above 10 °C lockout).
        let env_warm = cooling_env(28.0, 20.0);
        cooler
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: None,
            })
            .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        cooler.update_control(&env_warm);
        cooler
            .step(&env_warm, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert!(
            ports.thermal[0].sensible_gain_w < 0.0,
            "expected sensible cooling (negative thermal gain) at 20 °C OAT, got {}",
            ports.thermal[0].sensible_gain_w
        );
        assert!(
            ports.electrical.net_active_w() > 0.0,
            "expected positive electrical draw during cooling, got {}",
            ports.electrical.net_active_w()
        );
    }

    /// When OAT drops below `min_oat_cooling_c`, the cooling compressor is
    /// locked out: zero sensible cooling output and zero compressor power.
    #[test]
    fn ashp_cooler_locked_out_below_min_cooling_lockout() {
        use crate::{HeatPumpCommonConfig, HeatPumpCoolerConfig};

        let typed_hp = EquipmentConfig::from_typed(
            "test".to_string(),
            "ASHP Cooler".to_string(),
            HeatPumpCoolerConfig {
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut cooler = HpCooler::ashp_cooler(typed_hp.clone());
        cooler.init(&typed_hp, &cooling_env(28.0, 35.0)).unwrap();

        // OAT at 5 °C (< 10 °C lockout), zone well above cooling setpoint.
        let env_cold = cooling_env(28.0, 5.0);
        cooler
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: None,
            })
            .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        cooler.update_control(&env_cold);
        cooler
            .step(&env_cold, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(
            ports.thermal[0].sensible_gain_w, 0.0,
            "cooling compressor must be locked out (zero sensible output) at 5 °C OAT",
        );
        // A directly constructed cooler defaults to 0 W: the paired heater,
        // not the cooler, owns the crankcase load.
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "direct cooler default must draw no crankcase power when the compressor is locked out"
        );
    }

    /// Reactive-power contract for the ASHP cooler (delegated to the inner
    /// AirConditioner): per-component Q (compressor pf 0.96, fan pf 0.87,
    /// crankcase resistive Q=0), REACTIVE declared, port/CoreOutput/telemetry
    /// agree. Off ⇒ Q == 0.
    #[test]
    fn ashp_cooler_reactive_power_pf_and_channels_agree() {
        let cfg = base_config();
        let mut eq = HpCooler::ashp_cooler(cfg.clone());
        let env = cooling_env(28.0, 35.0);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "ASHP cooler must declare REACTIVE"
        );
        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let p_w = ports.electrical.load_power_w;
        assert!(p_w > 0.0, "cooling call must draw real power");
        let compressor_w = eq
            .telemetry()
            .get(hares_types::telemetry_keys::COMPRESSOR_KW)
            .expect("compressor");
        let fan_w = eq
            .telemetry()
            .get(hares_types::telemetry_keys::FAN_KW)
            .expect("fan");
        assert!(compressor_w > 0.0 && fan_w > 0.0);
        let q = ports.electrical.reactive_power_var;
        // Per-component: Q = P_comp·tan(acos(0.96)) + P_fan·tan(acos(0.87)).
        let expected = compressor_w * 0.96_f64.acos().tan() + fan_w * 0.87_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-9,
            "per-component Q must be comp·tan(acos(0.96)) + fan·tan(acos(0.87)): \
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
                .get(hares_types::telemetry_keys::REACTIVE_POWER_KVAR)
                .expect("telemetry Q")
                .to_bits(),
            q.to_bits(),
            "telemetry Q must equal port Q"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("core contract must hold with REACTIVE declared");

        // Off case: zone in deadband (21 °C) ⇒ no cooling call ⇒ Q == 0.
        let off_env = cooling_env(21.0, 20.0);
        eq.update_control(&off_env);
        let mut off_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&off_env, Duration::from_secs(60), &mut off_ports)
            .unwrap();
        assert_eq!(off_ports.electrical.reactive_power_var, 0.0, "off ⇒ Q == 0");
    }

    /// Reactive-power contract for the GSHP cooler: per-component Q — the
    /// inner AirConditioner contributes compressor (pf 0.96) + fan (pf 0.87),
    /// and the ground-loop pump adds its circulation-pump-motor component
    /// (pf 0.84, `hvac::reactive::LOOP_PUMP_ZIP`). Port/CoreOutput/telemetry
    /// all agree on the combined value.
    #[test]
    fn gshp_cooler_reactive_power_folds_pump_into_unit_total() {
        let cfg = EquipmentConfig::from_typed(
            "gshp_cooler".to_string(),
            "GSHP Cooler".to_string(),
            crate::HeatPumpCoolerConfig {
                common: crate::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(0.33),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let mut eq = GshpCooler::new(cfg.clone());
        let env = cooling_env(28.0, 10.0);
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        })
        .unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "GSHP cooler must declare REACTIVE"
        );
        assert_eq!(
            eq.pump_zip,
            crate::hvac::reactive::LOOP_PUMP_ZIP,
            "loop pump component uses the pump motor ZIP (pf 0.84)"
        );
        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let p_w = ports.electrical.load_power_w;
        assert!(p_w > 0.0, "GSHP cooling call must draw real power");
        let compressor_w = eq
            .telemetry()
            .get(hares_types::telemetry_keys::COMPRESSOR_KW)
            .expect("compressor");
        let fan_w = eq
            .telemetry()
            .get(hares_types::telemetry_keys::FAN_KW)
            .expect("fan");
        let pump_w = eq
            .telemetry()
            .get(hares_types::telemetry_keys::PUMP_POWER_KW)
            .expect("pump");
        assert!(
            compressor_w > 0.0 && fan_w > 0.0 && pump_w > 0.0,
            "compressor, fan, and loop pump must all draw power: \
             comp={compressor_w} fan={fan_w} pump={pump_w}"
        );
        let q = ports.electrical.reactive_power_var;
        // Per-component: compressor 0.96, fan 0.87, loop pump 0.84.
        let expected = compressor_w * 0.96_f64.acos().tan()
            + fan_w * 0.87_f64.acos().tan()
            + pump_w * 0.84_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-9,
            "per-component Q must be comp·tan(acos(0.96)) + fan·tan(acos(0.87)) \
             + pump·tan(acos(0.84)): q={q}, expected={expected}, p={p_w}"
        );
        // Port, CoreOutput, and telemetry must all carry the combined value.
        let co_q = eq
            .core_output()
            .flows
            .reactive_power_var
            .expect("CoreOutput Q Some");
        assert_eq!(
            co_q.to_bits(),
            q.to_bits(),
            "CoreOutput Q must equal port Q"
        );
        let tel_q = eq
            .telemetry()
            .get(hares_types::telemetry_keys::REACTIVE_POWER_KVAR)
            .expect("telemetry Q");
        assert_eq!(
            tel_q.to_bits(),
            q.to_bits(),
            "telemetry Q must equal port Q"
        );
        // CoreOutput active must also include the pump (folded unit total).
        let co_w = match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("expected Consumption, got {other:?}"),
        };
        assert!(
            (co_w - p_w).abs() < 1e-6,
            "CoreOutput active must equal port active (pump folded in): co={co_w} port={p_w}"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("core contract must hold with REACTIVE declared");
    }

    /// Ground- and water-source coolers carry the fan override through the
    /// inner central-AC mapping and apply the pump override to the outer loop.
    #[test]
    fn secondary_pf_overrides_reach_both_loop_cooler_components() {
        for class in ["GSHP Cooler", "WSHP Cooler"] {
            let mut typed = base_config()
                .typed::<crate::HeatPumpCoolerConfig>()
                .expect("heat-pump cooler config");
            typed.common.enter_water_temp_c = Some(20.0);
            typed.common.secondary_pf = Some(crate::SecondaryMotorPfConfig {
                fan: Some(0.5),
                pump: Some(0.5),
            });
            let cfg =
                EquipmentConfig::from_typed(class.to_string(), class.to_string(), typed).unwrap();
            let mut eq: Box<dyn Equipment> = match class {
                "GSHP Cooler" => Box::new(GshpCooler::new(cfg.clone())),
                "WSHP Cooler" => Box::new(WshpCooler::new(cfg.clone())),
                _ => unreachable!("the case list names both loop coolers"),
            };
            let env = cooling_env(28.0, 35.0);
            eq.init(&cfg, &env).unwrap();
            eq.apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: None,
            })
            .unwrap();
            eq.update_control(&env);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

            let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).expect("compressor");
            let fan_w = eq.telemetry().get(tk::FAN_KW).expect("fan");
            let pump_w = eq.telemetry().get(tk::PUMP_POWER_KW).expect("pump");
            assert!(compressor_w > 0.0 && fan_w > 0.0 && pump_w > 0.0, "{class}");
            let expected = compressor_w * 0.96_f64.acos().tan()
                + fan_w * 0.5_f64.acos().tan()
                + pump_w * 0.5_f64.acos().tan();
            assert!(
                (ports.electrical.reactive_power_var - expected).abs() < 1e-9,
                "{class}: Q must use overridden fan and pump pf 0.5, got {}",
                ports.electrical.reactive_power_var
            );
        }
    }

    /// Rule R1 regression for the ASHP cooler: twin instances — one with the
    /// class pf 0.96, one with a constant-power sidecar override — must produce
    /// bit-identical real power at every step and voltage.
    #[test]
    fn ashp_cooler_real_power_follows_the_row_and_reactive_follows_pf() {
        let config_pf = base_config();
        let mut config_nopf = config_pf.clone();
        config_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let mut eq_pf = HpCooler::ashp_cooler(config_pf.clone());
        let mut eq_nopf = HpCooler::ashp_cooler(config_nopf.clone());
        let mut env = cooling_env(28.0, 35.0);
        eq_pf.init(&config_pf, &env).unwrap();
        eq_nopf.init(&config_nopf, &env).unwrap();
        for eq in [&mut eq_pf, &mut eq_nopf] {
            eq.apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: None,
            })
            .unwrap();
        }

        let mut any_reactive = false;
        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            env.grid.voltage_pu = *v;
            eq_pf.update_control(&env);
            eq_nopf.update_control(&env);
            let mut ports_pf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            let mut ports_nopf = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq_pf
                .step(&env, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&env, Duration::from_secs(60), &mut ports_nopf)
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
            env.current_time += ChronoDuration::minutes(1);
        }
        assert!(
            any_reactive,
            "the pf 0.96 twin must produce reactive power while cooling"
        );
    }

    #[test]
    fn hp_cooler_take_health_counts_forwards_to_inner_air_conditioner() {
        let mut eq = HpCooler::ashp_cooler(base_config());
        eq.inner.core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let _ = eq.inner.core.hvac.evaluate_biquadratic(4, 20.0, 30.0);
        assert_eq!(
            Equipment::take_health_counts(&mut eq).curve_index_clamps,
            1,
            "the cooler must surface the inner air conditioner's clamp counter"
        );
    }

    #[test]
    fn gshp_cooler_take_health_counts_forwards_to_inner_air_conditioner() {
        let mut eq = GshpCooler::new(base_config());
        eq.inner.core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let _ = eq.inner.core.hvac.evaluate_biquadratic(4, 20.0, 30.0);
        assert_eq!(
            Equipment::take_health_counts(&mut eq).curve_index_clamps,
            1,
            "the cooler must surface the inner air conditioner's clamp counter"
        );
    }

    #[test]
    fn wshp_cooler_take_health_counts_forwards_to_inner_air_conditioner() {
        let mut eq = WshpCooler::new(base_config());
        eq.inner.core.hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let _ = eq.inner.core.hvac.evaluate_biquadratic(4, 20.0, 30.0);
        assert_eq!(
            Equipment::take_health_counts(&mut eq).curve_index_clamps,
            1,
            "the cooler must surface the inner air conditioner's clamp counter"
        );
    }

    /// Every cooler mapper forwards all five curve fields: explicit typed
    /// curves reach the inner air conditioner and report the `User` source.
    #[test]
    fn cooler_mappers_forward_explicit_curve_fields() {
        fn assert_user_curves(class: &str, hvac: &crate::hvac::HvacEquipment) {
            assert_eq!(
                hvac.config.biquadratic_coeffs[0][0], 2.0,
                "{class} capacity curve"
            );
            assert_eq!(
                hvac.config.biquadratic_coeffs[1][0], 0.5,
                "{class} EIR curve"
            );
            assert_eq!(
                hvac.config.eir_plr_coefficients,
                Some(vec![[0.72, 0.28, 0.0]]),
                "{class} PLR coefficients"
            );
            assert_eq!(
                hvac.config.cap_ff_coeffs,
                vec![[0.5, 0.5, 0.0]],
                "{class} cap_ff"
            );
            assert_eq!(
                hvac.config.eir_ff_coeffs,
                vec![[1.0, 0.0, 0.0]],
                "{class} eir_ff"
            );
            assert_eq!(
                hvac.config.biquadratic_curve_source,
                crate::hvac::default_curves::BiquadraticCurveSource::User,
                "{class} curve source"
            );
        }

        let data = serde_json::json!({
            "zone_id": 1,
            "cooling_capacity_w": 8_000.0,
            "cooling_eir": 0.33,
            "number_of_speeds": 1,
            "capacity_biquadratic_coeffs": "[[2.0,0,0,0,0,0]]",
            "eir_biquadratic_coeffs": "[[0.5,0,0,0,0,0]]",
            "eir_plr_coefficients": "[0.72,0.28,0.0]",
            "cap_ff_coeffs": "[[0.5,0.5,0.0]]",
            "eir_ff_coeffs": "[[1.0,0.0,0.0]]",
        });
        let env = cooling_env(21.0, 35.0);

        let cfg = typed_config(data.clone(), "ASHP Cooler");
        let mut ashp = HpCooler::ashp_cooler(cfg.clone());
        ashp.init(&cfg, &env).expect("ASHP cooler init");
        assert_user_curves("ASHP Cooler", &ashp.inner.core.hvac);

        let cfg = typed_config(data.clone(), "GSHP Cooler");
        let mut gshp = GshpCooler::new(cfg.clone());
        gshp.init(&cfg, &env).expect("GSHP cooler init");
        assert_user_curves("GSHP Cooler", &gshp.inner.core.hvac);

        let cfg = typed_config(data, "WSHP Cooler");
        let mut wshp = WshpCooler::new(cfg.clone());
        wshp.init(&cfg, &env).expect("WSHP cooler init");
        assert_user_curves("WSHP Cooler", &wshp.inner.core.hvac);
    }

    /// A paired ground- or water-source heat pump cooler must identify itself
    /// on the cooling axis so companion-interlock planning does not classify
    /// its pair identity as a second heater.
    #[test]
    fn gshp_and_wshp_coolers_expose_pair_identity_with_a_cooling_minimum_oat() {
        let data = serde_json::json!({
            "zone_id": 1,
            "cooling_capacity_w": 8_000.0,
            "cooling_eir": 0.33,
            "number_of_speeds": 1,
            "compressor_pair_id": "hp-pair-1",
            "min_oat_cooling_c": 5.0,
        });
        let env = cooling_env(21.0, 35.0);
        for class in ["GSHP Cooler", "WSHP Cooler"] {
            let cfg = typed_config(data.clone(), class);
            let mut eq: Box<dyn Equipment> = if class == "GSHP Cooler" {
                Box::new(GshpCooler::new(cfg.clone()))
            } else {
                Box::new(WshpCooler::new(cfg.clone()))
            };
            eq.init(&cfg, &env).expect("cooler init");
            assert_eq!(eq.compressor_pair_id(), Some("hp-pair-1"), "{class}");
            assert!(
                eq.cooling_min_oat_c().is_some(),
                "{class} must identify itself on the cooling axis"
            );
        }
    }

    /// A GSHP or WSHP cooler with no explicit curves keeps its equipment-type
    /// `GSHP_COOLING_*` defaults: at the ISO 13256-1 GLHP rated point
    /// (19.4 C wet-bulb, 15 C entering water) both the capacity and EIR factors
    /// read ~1.000 rather than the central-AC pair's clobbered ~1.161 / ~0.626.
    #[test]
    fn gshp_and_wshp_coolers_preserve_gshp_cooling_defaults() {
        fn assert_gshp_defaults(class: &str, hvac: &crate::hvac::HvacEquipment) {
            assert_eq!(
                hvac.config.biquadratic_curve_source,
                crate::hvac::default_curves::BiquadraticCurveSource::Default,
                "{class} must keep its equipment-type default curves"
            );
            let capacity_factor = hvac.evaluate_biquadratic(0, 19.4, 15.0);
            let eir_factor = hvac.evaluate_biquadratic(1, 19.4, 15.0);
            assert!(
                (capacity_factor - 1.0).abs() < 1e-6,
                "{class} capacity factor at the GLHP rated point must be ~1.000, got {capacity_factor}"
            );
            assert!(
                (eir_factor - 1.0).abs() < 1e-6,
                "{class} EIR factor at the GLHP rated point must be ~1.000, got {eir_factor}"
            );
        }

        let data = serde_json::json!({
            "zone_id": 1,
            "cooling_capacity_w": 8_000.0,
            "cooling_eir": 0.33,
            "number_of_speeds": 1,
        });
        let env = cooling_env(21.0, 35.0);

        let cfg = typed_config(data.clone(), "GSHP Cooler");
        let mut gshp = GshpCooler::new(cfg.clone());
        gshp.init(&cfg, &env).expect("GSHP cooler init");
        assert_gshp_defaults("GSHP Cooler", &gshp.inner.core.hvac);

        let cfg = typed_config(data, "WSHP Cooler");
        let mut wshp = WshpCooler::new(cfg.clone());
        wshp.init(&cfg, &env).expect("WSHP cooler init");
        assert_gshp_defaults("WSHP Cooler", &wshp.inner.core.hvac);
    }

    /// A heat-pump cooler config whose curve set disagrees with the flat
    /// temperature bound, so init raises a warning the cooler must deliver.
    fn warning_curve_config(class: &str) -> EquipmentConfig {
        let curves = crate::HvacCurveSetConfig {
            stages: vec![crate::HvacStageCurvesConfig {
                capacity_ft: Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                eir_ft: Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                ..Default::default()
            }],
            bounds: Some(crate::HvacCurveBoundsConfig {
                x1_min_c: Some(13.0),
                x1_max_c: Some(24.0),
                ..Default::default()
            }),
            rated_point: None,
        };
        let common = crate::HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            zone_id: Some(1),
            cooling_capacity_w: Some(8_000.0),
            cooling_eir: Some(0.33),
            enter_water_temp_c: Some(20.0),
            biquadratic_x1_min: Some(12.0),
            biquadratic_x1_max: Some(25.0),
            curves: Some(curves),
            ..Default::default()
        };
        EquipmentConfig::from_typed(
            class.to_string(),
            class.to_string(),
            crate::HeatPumpCoolerConfig {
                common,
                ..Default::default()
            },
        )
        .expect("cooler config builds")
    }

    /// Every heat-pump cooler delivers its inner unit's init warnings through
    /// `Equipment::drain_warnings`, and drains them exactly once.
    #[test]
    fn heat_pump_coolers_drain_warnings_once() {
        let env = cooling_env(21.0, 10.0);
        let mut coolers: Vec<(&str, Box<dyn Equipment>)> = vec![
            (
                "ASHP Cooler",
                Box::new(HpCooler::ashp_cooler(warning_curve_config("ASHP Cooler"))),
            ),
            (
                "GSHP Cooler",
                Box::new(GshpCooler::new(warning_curve_config("GSHP Cooler"))),
            ),
            (
                "WSHP Cooler",
                Box::new(WshpCooler::new(warning_curve_config("WSHP Cooler"))),
            ),
        ];
        for (class, cooler) in coolers.iter_mut() {
            let cfg = warning_curve_config(class);
            cooler.init(&cfg, &env).expect("cooler init");
            let mut first = Vec::new();
            cooler.drain_warnings(&mut first);
            assert!(
                !first.is_empty(),
                "{class} must deliver its init warnings, got none"
            );
            let mut second = Vec::new();
            cooler.drain_warnings(&mut second);
            assert!(second.is_empty(), "{class} must drain its warnings once");
        }
    }

    #[test]
    fn cooler_design_airflow_defaults_to_own_max_and_rejects_invalid_values() {
        let env = cooling_env(24.0, 35.0);
        let cfg = base_config();
        let mut eq = HpCooler::ashp_cooler(cfg.clone());
        eq.init(&cfg, &env).expect("ASHP cooler inits");
        let own_max = eq.inner.core.hvac.config.airflow_m3_s_per_w * 8_000.0;
        assert!(
            (eq.inner.core.hvac.config.design_airflow_m3_s - own_max).abs() < 1e-15,
            "an absent cooler design airflow must default to own max: expected {own_max}, got {}",
            eq.inner.core.hvac.config.design_airflow_m3_s
        );

        for bad in [0.0, -1.0, own_max * 0.5] {
            let mut typed = cfg
                .typed::<crate::HeatPumpCoolerConfig>()
                .expect("cooler config deserializes");
            typed.common.design_airflow_m3_s = Some(bad);
            let bad_cfg = EquipmentConfig::from_typed(
                "HP-Cooler-BAD".to_string(),
                "ASHP Cooler".to_string(),
                typed,
            )
            .expect("finite invalid values deserialize");
            let mut eq = HpCooler::ashp_cooler(bad_cfg.clone());
            let err = eq
                .init(&bad_cfg, &env)
                .expect_err("an invalid cooler design airflow must fail closed");
            assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");
        }

        let mut typed = cfg
            .typed::<crate::HeatPumpCoolerConfig>()
            .expect("cooler config deserializes");
        typed.common.design_airflow_m3_s = Some(f64::NAN);
        let err = typed
            .validate()
            .expect_err("a non-finite cooler design airflow must fail validation");
        assert!(err.to_string().contains("design_airflow_m3_s"), "{err}");

        let explicit = own_max * 1.25;
        let mut typed = cfg
            .typed::<crate::HeatPumpCoolerConfig>()
            .expect("cooler config deserializes");
        typed.common.design_airflow_m3_s = Some(explicit);
        let explicit_cfg = EquipmentConfig::from_typed(
            "HP-Cooler-Explicit".to_string(),
            "ASHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::ashp_cooler(explicit_cfg.clone());
        eq.init(&explicit_cfg, &env)
            .expect("an explicit cooler design airflow above own max is accepted");
        assert_eq!(eq.inner.core.hvac.config.design_airflow_m3_s, explicit);
    }

    #[test]
    fn checkpoint_version_is_pinned_at_ten() {
        assert_eq!(<HpCooler as Equipment>::checkpoint_version(), 10);
        assert_eq!(<GshpCooler as Equipment>::checkpoint_version(), 10);
        assert_eq!(<WshpCooler as Equipment>::checkpoint_version(), 10);
        let environment = cooling_env(26.0, 35.0);
        for class in ["ASHP Cooler", "MSHP Cooler", "GSHP Cooler", "WSHP Cooler"] {
            let cfg = cooler_config_with_controller(class, HvacControllerMetadata::default());
            let mut eq = cooler_for_class(class, &cfg);
            eq.init(&cfg, &environment).unwrap();
            let blob = eq.save_state().unwrap();
            assert_eq!(
                u32::from_le_bytes(blob[..4].try_into().unwrap()),
                10,
                "{class}: checkpoint blob header must match AC version 10"
            );
        }
    }

    #[test]
    fn heat_pump_cooler_duct_distribution_follows_four_tiers() {
        let env = dynamic_cooling_env();
        // Tier 1: explicit dse_cool discards losses outdoors for both the
        // Some and None duct-zone spellings.
        for duct_zone_id in [Some(2), None] {
            let mut duct = dynamic_duct_config(duct_zone_id, Some(0.8));
            if duct_zone_id.is_none() {
                duct.duct_zone_type = None;
            }
            let cfg = dynamic_cooler_config("ASHP Cooler", duct);
            let mut eq = HpCooler::ashp_cooler(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            assert!(!eq.inner.core.hvac.dynamic_ducts_active());
            assert!((eq.inner.core.hvac.effective_duct_dse() - 0.8).abs() < 1e-12);
            eq.set_duct_step_context(balanced_duct_context());
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -4_000.0,
                degraded: false,
            })
            .unwrap();
            assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            let duct_loss: f64 = ports
                .thermal
                .iter()
                .filter(|item| item.zone == ZoneId(2))
                .map(|item| item.sensible_for_category(hares_types::ThermalCategory::DuctLoss))
                .sum();
            assert_eq!(
                duct_loss, 0.0,
                "Tier 1 must contribute zero duct-zone DuctLoss"
            );
        }

        // Tier 2: complete dynamic geometry.
        let cfg = dynamic_cooler_config("ASHP Cooler", dynamic_duct_config(Some(2), None));
        let mut dynamic = HpCooler::ashp_cooler(cfg.clone());
        dynamic.init(&cfg, &env).unwrap();
        assert!(dynamic.inner.core.hvac.dynamic_ducts_active());

        // Tier 3: corrected static ASHRAE 152 for static geometry without UA
        // fields; the modeled zone splits a duct fraction, unmodeled is Credit.
        let cfg = dynamic_cooler_config("ASHP Cooler", static_duct_config(Some(2)));
        let mut already = HpCooler::ashp_cooler(cfg.clone());
        already.init(&cfg, &env).unwrap();
        assert!(!already.inner.core.hvac.dynamic_ducts_active());
        let dse = already.inner.core.hvac.effective_duct_dse();
        assert!(dse > 0.0 && dse < 1.0);
        already.set_duct_step_context(balanced_duct_context());
        let mut ports = PortSlots::from_declarations(already.ports());
        already.update_control(&env);
        already
            .step(&env, Duration::from_secs(900), &mut ports)
            .unwrap();
        let duct_loss: f64 = ports
            .thermal
            .iter()
            .filter(|item| item.zone == ZoneId(2))
            .map(|item| item.sensible_for_category(hares_types::ThermalCategory::DuctLoss))
            .sum();
        assert!(
            duct_loss < 0.0,
            "Tier 3 must deposit duct-zone loss, got {duct_loss}"
        );
        let cfg = dynamic_cooler_config("ASHP Cooler", static_duct_config(None));
        let mut credit = HpCooler::ashp_cooler(cfg.clone());
        credit.init(&cfg, &env).unwrap();
        assert!(!credit.inner.core.hvac.dynamic_ducts_active());
        let credit_dse = credit.inner.core.hvac.effective_duct_dse();
        assert!(credit_dse > 0.0 && credit_dse < 1.0);

        // Tier 4: conditioned-space and absent ducts are unity.
        let cfg = dynamic_cooler_config("ASHP Cooler", static_duct_config(Some(1)));
        let mut conditioned = HpCooler::ashp_cooler(cfg.clone());
        conditioned.init(&cfg, &env).unwrap();
        assert_eq!(conditioned.inner.core.hvac.effective_duct_dse(), 1.0);
        let cfg = dynamic_cooler_config("ASHP Cooler", crate::DuctConfig::default());
        let mut absent = HpCooler::ashp_cooler(cfg.clone());
        absent.init(&cfg, &env).unwrap();
        assert_eq!(absent.inner.core.hvac.effective_duct_dse(), 1.0);
    }

    #[test]
    fn dynamic_cooling_closes_on_every_heat_pump_cooler_class() {
        for class in ["ASHP Cooler", "MSHP Cooler", "GSHP Cooler", "WSHP Cooler"] {
            let cfg = dynamic_cooler_config(class, dynamic_duct_config(Some(2), None));
            let env = dynamic_cooling_env();
            let mut eq: Box<dyn Equipment> =
                EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
            eq.init(&cfg, &env).unwrap();
            eq.set_sequential_allocation_mode(true);
            eq.set_duct_step_context(balanced_duct_context());
            eq.apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: None,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -4_500.0,
                degraded: false,
            })
            .unwrap();
            assert_eq!(eq.update_control(&env), OperatingMode::Cooling, "{class}");
            assert!(
                eq.ideal_capacity_has_delivery(&env, 24.0, -4_500.0),
                "{class}"
            );
            let empty = PortSlots::from_declarations(eq.ports());
            let mut ports = empty.clone();
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            let served = ports
                .thermal
                .iter()
                .find(|item| item.zone == ZoneId(1))
                .map(|item| item.sensible_for_category(hares_types::ThermalCategory::HvacCooling))
                .unwrap_or(0.0);
            assert!(
                (served + 4_500.0).abs() < 1e-3,
                "{class}: served {served} must close the -4500 W request"
            );
            let duct = ports
                .thermal
                .iter()
                .find(|item| item.zone == ZoneId(2))
                .map(|item| item.sensible_for_category(hares_types::ThermalCategory::DuctLoss))
                .unwrap_or(0.0);
            assert!(
                duct != 0.0,
                "{class}: physical duct-zone gain must be deposited"
            );
            assert!(
                eq.telemetry()
                    .get(tk::DUCT_LOSS_W)
                    .unwrap_or(0.0)
                    .is_finite(),
                "{class}"
            );
            assert!(
                eq.telemetry()
                    .get(tk::DUCT_INFILTRATION_W)
                    .unwrap_or(f64::NAN)
                    .is_finite(),
                "{class}"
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
    fn dynamic_cooling_checkpoint_and_preview_reuse_match_continuous_step() {
        let cfg = dynamic_cooler_config("ASHP Cooler", dynamic_duct_config(Some(2), None));
        let env = dynamic_cooling_env();
        let mut continuous = HpCooler::ashp_cooler(cfg.clone());
        continuous.init(&cfg, &env).unwrap();
        continuous.set_duct_step_context(balanced_duct_context());
        continuous
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -4_500.0,
                degraded: false,
            })
            .unwrap();
        assert_eq!(continuous.update_control(&env), OperatingMode::Cooling);
        let mut continuous_ports = PortSlots::from_declarations(continuous.ports());
        continuous
            .step(&env, Duration::from_secs(900), &mut continuous_ports)
            .unwrap();
        let blob = continuous.save_state().unwrap();
        let mut restored = HpCooler::ashp_cooler(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&blob).unwrap();
        restored.set_duct_step_context(balanced_duct_context());
        restored
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -4_500.0,
                degraded: false,
            })
            .unwrap();
        assert_eq!(restored.update_control(&env), OperatingMode::Cooling);
        let mut restored_ports = PortSlots::from_declarations(restored.ports());
        restored
            .step(&env, Duration::from_secs(900), &mut restored_ports)
            .unwrap();
        for key in [
            tk::SENSIBLE_COOLING_W,
            tk::LATENT_COOLING_W,
            tk::DUCT_LOSS_W,
            tk::DUCT_INFILTRATION_W,
            tk::ELECTRIC_KW,
            tk::PART_LOAD_RATIO,
        ] {
            assert_eq!(
                continuous.telemetry().get(key).map(f64::to_bits),
                restored.telemetry().get(key).map(f64::to_bits),
                "{key} must resume bitwise on the first post-restore step"
            );
        }
    }

    fn port_zone_pairs(eq: &dyn Equipment) -> Vec<String> {
        let mut pairs: Vec<_> = eq
            .ports()
            .iter()
            .map(|p| format!("{:?}:{:?}", p.port_type, p.zone))
            .collect();
        pairs.sort_unstable();
        pairs
    }

    #[test]
    fn cooler_wrapper_ports_follow_duct_sealing_updates_and_restores() {
        use hares_types::{DuctDistributionMode, DuctSealingUpdate, PortType};

        let env = dynamic_cooling_env();
        for class in ["ASHP Cooler", "GSHP Cooler", "WSHP Cooler"] {
            let mut latent = dynamic_duct_config(Some(2), None);
            latent.duct_supply_leakage_frac = None;
            latent.duct_return_leakage_frac = None;
            let cfg = dynamic_cooler_config(class, latent);
            let mut eq = cooler_for_class(class, &cfg);
            eq.init(&cfg, &env).unwrap();
            let initial_ports = port_zone_pairs(&*eq);
            let duct_humidity = format!("{:?}:{:?}", PortType::Humidity, Some(ZoneId(2)));
            let served_humidity = format!("{:?}:{:?}", PortType::Humidity, Some(ZoneId(1)));
            assert!(
                initial_ports.contains(&duct_humidity),
                "{class}: the static duct zone declares its humidity port"
            );
            let blob = eq.save_state().unwrap();
            let rollback = eq.save_rollback_state().unwrap();

            assert!(
                eq.apply_duct_sealing(DuctSealingUpdate {
                    supply_leakage_frac: Some(0.05),
                    return_leakage_frac: Some(0.03),
                    ..DuctSealingUpdate::default()
                })
                .unwrap(),
                "{class}: completing dynamic geometry applies"
            );
            assert_eq!(
                eq.duct_distribution().unwrap().mode,
                DuctDistributionMode::Dynamic,
                "{class}: leakage activation moves the unit to dynamic ducts"
            );

            assert!(
                eq.apply_duct_sealing(DuctSealingUpdate {
                    dse: Some(1.0),
                    ..DuctSealingUpdate::default()
                })
                .unwrap(),
                "{class}: an explicit DSE update applies"
            );
            assert_eq!(
                eq.duct_distribution().unwrap().mode,
                DuctDistributionMode::Static,
                "{class}: an explicit DSE update leaves dynamic ducts"
            );
            let dropped_ports = port_zone_pairs(&*eq);
            assert!(
                !dropped_ports.contains(&duct_humidity),
                "{class}: the outer ports must follow a duct-zone port drop; got {dropped_ports:?}"
            );
            assert!(
                dropped_ports.contains(&served_humidity),
                "{class}: the served zone keeps its humidity port"
            );

            eq.load_state(&blob).unwrap();
            assert_eq!(
                port_zone_pairs(&*eq),
                initial_ports,
                "{class}: load_state must resync the outer ports"
            );

            eq.apply_duct_sealing(DuctSealingUpdate {
                dse: Some(1.0),
                ..DuctSealingUpdate::default()
            })
            .unwrap();
            assert!(!port_zone_pairs(&*eq).contains(&duct_humidity));
            assert!(
                matches!(
                    eq.rollback_state(&rollback),
                    crate::ComponentRollback::Restored
                ),
                "{class}: rollback restores the pre-update snapshot"
            );
            assert_eq!(
                port_zone_pairs(&*eq),
                initial_ports,
                "{class}: rollback_state must resync the outer ports"
            );
        }
    }

    #[test]
    fn mini_split_cooler_rejects_live_duct_sealing() {
        let mut typed = dynamic_cooler_config("MSHP Cooler", dynamic_duct_config(Some(2), None))
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.is_mini_split = true;
        let cfg = EquipmentConfig::from_typed(
            "MSHP Cooler".to_string(),
            "MSHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        eq.init(&cfg, &dynamic_cooling_env()).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            &mut eq,
            "mini-split heat pump cooler",
        );
    }

    #[test]
    fn mshp_cooler_rejects_live_duct_sealing_even_when_is_mini_split_flag_is_false() {
        let mut typed = dynamic_cooler_config("MSHP Cooler", dynamic_duct_config(Some(2), None))
            .typed::<crate::HeatPumpCoolerConfig>()
            .unwrap();
        typed.common.is_mini_split = false;
        let cfg = EquipmentConfig::from_typed(
            "MSHP Cooler".to_string(),
            "MSHP Cooler".to_string(),
            typed,
        )
        .unwrap();
        let mut eq = HpCooler::mshp_cooler(cfg.clone());
        eq.init(&cfg, &dynamic_cooling_env()).unwrap();
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            &mut eq,
            "class-constructed MSHP cooler with is_mini_split=false",
        );

        let mut sample_cfg =
            crate::sample_config::sample_config_for_class("MSHP Cooler").expect("sample MSHP");
        let mut sample_typed = sample_cfg
            .typed::<crate::HeatPumpCoolerConfig>()
            .expect("typed sample MSHP");
        sample_typed.common.is_mini_split = false;
        sample_cfg = EquipmentConfig::from_typed(
            "MSHP Cooler".to_string(),
            "MSHP Cooler".to_string(),
            sample_typed,
        )
        .expect("typed MSHP config");
        let mut zone_map = hares_types::ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                hares_types::ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        sample_cfg.zone_map = Some(zone_map);
        let registry = crate::EquipmentRegistry::new();
        let mut reg_eq = registry
            .create("MSHP Cooler", sample_cfg.clone())
            .expect("create MSHP Cooler");
        reg_eq
            .init(&sample_cfg, &dynamic_cooling_env())
            .expect("init MSHP Cooler");
        crate::hvac::duct_distribution::assert_duct_sealing_unsupported(
            reg_eq.as_mut(),
            "registry-constructed MSHP cooler with is_mini_split=false",
        );
    }

    fn cooler_config_with_controller(
        class: &str,
        metadata: HvacControllerMetadata,
    ) -> EquipmentConfig {
        let mut typed = single_stage_cooler_config(class)
            .typed::<crate::HeatPumpCoolerConfig>()
            .expect("cooler config deserializes");
        if class == "MSHP Cooler" {
            typed.common.is_mini_split = true;
        }
        let mut cfg =
            EquipmentConfig::from_typed(class.to_string(), class.to_string(), typed).unwrap();
        cfg.hvac_controller = metadata;
        cfg
    }

    fn cooler_for_class(class: &str, cfg: &EquipmentConfig) -> Box<dyn Equipment> {
        match class {
            "ASHP Cooler" => Box::new(HpCooler::ashp_cooler(cfg.clone())),
            "MSHP Cooler" => Box::new(HpCooler::mshp_cooler(cfg.clone())),
            "GSHP Cooler" => Box::new(GshpCooler::new(cfg.clone())),
            "WSHP Cooler" => Box::new(WshpCooler::new(cfg.clone())),
            other => panic!("unknown cooler class {other}"),
        }
    }

    #[test]
    fn hvac_continuity_resets_cooler_wrapper_state_and_republishes_core_output() {
        let environment = cooling_env(30.0, 35.0);
        macro_rules! check {
            ($label:literal, $class:literal, $new:expr) => {{
                let cfg = single_stage_cooler_config($class);
                let mut donor = ($new)(cfg.clone());
                donor.init(&cfg, &environment).unwrap();
                donor
                    .apply_control(&ControlSignal::ThermalSetpoint {
                        heating_setpoint_c: Some(20.0),
                        cooling_setpoint_c: Some(25.0),
                        deadband_c: Some(1.0),
                    })
                    .unwrap_or_else(|err| panic!("{}: donor signal: {err}", $label));
                let donor_setpoints = donor.thermostat_setpoint_state();
                let state = donor
                    .capture_continuity_state()
                    .unwrap_or_else(|| panic!("{}: cooler captures continuity", $label));

                let mut replacement = ($new)(cfg.clone());
                replacement.init(&cfg, &environment).unwrap();
                replacement.update_control(&environment);
                let mut ports = PortSlots::from_declarations(replacement.ports());
                replacement
                    .step(&environment, Duration::from_secs(60), &mut ports)
                    .unwrap_or_else(|err| panic!("{}: prior step: {err}", $label));
                assert!(
                    replacement.last_nominal_draw_w.is_some(),
                    "{}: precondition: prior run records its nominal draw",
                    $label
                );
                assert!(
                    replacement.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0) > 0.0,
                    "{}: precondition: prior run publishes a live draw",
                    $label
                );

                replacement
                    .apply_continuity_state(&state)
                    .unwrap_or_else(|err| panic!("{}: continuity applies: {err}", $label));

                assert_eq!(
                    replacement.last_nominal_draw_w, None,
                    "{}: wrapper-local nominal draw resets",
                    $label
                );
                assert_eq!(
                    replacement.inner.core.hvac.runtime.duty_cycle, 0.0,
                    "{}: shared timer state resets",
                    $label
                );
                assert_eq!(
                    replacement.inner.core.hvac.control.max_capacity_fraction, 1.0,
                    "{}: shared capacity cap resets",
                    $label
                );
                assert_eq!(
                    replacement.thermostat_setpoint_state(),
                    donor_setpoints,
                    "{}: thermostat setpoints transfer",
                    $label
                );
                assert_eq!(
                    replacement.telemetry().get(tk::ELECTRIC_KW),
                    Some(0.0),
                    "{}: stale electric draw clears",
                    $label
                );
                assert_eq!(
                    replacement.telemetry().get(tk::OPERATING_MODE),
                    Some(OperatingMode::Off.as_code()),
                    "{}: reset immediate mode publishes",
                    $label
                );
                assert_eq!(
                    replacement.telemetry().get(tk::PART_LOAD_FACTOR),
                    Some(1.0),
                    "{}: part-load baseline publishes",
                    $label
                );
                assert_eq!(
                    replacement.core_output.state.operating_mode,
                    Some(OperatingMode::Off),
                    "{}: wrapper core output resets",
                    $label
                );
                assert_eq!(
                    replacement.core_output.state.setpoint_c,
                    Some(replacement.inner.core.hvac.effective_setpoints().cooling_c),
                    "{}: wrapper core output publishes the transferred cooling setpoint",
                    $label
                );
                hares_types::validate_core_contract(
                    replacement.descriptor(),
                    replacement.core_output(),
                    &mut Vec::new(),
                )
                .unwrap_or_else(|err| panic!("{}: core contract: {err}", $label));
            }};
        }
        check!("GSHP Cooler", "GSHP Cooler", GshpCooler::new);
        check!("WSHP Cooler", "WSHP Cooler", WshpCooler::new);
    }

    mod crankcase_tests;
}
