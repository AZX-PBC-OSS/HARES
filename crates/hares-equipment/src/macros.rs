//! Shared procedural macros for equipment boilerplate reduction.

/// Generate a full `impl Equipment for $outer` block that delegates every
/// trait method to `self.$inner`.
///
/// The inner field must expose the same method signatures as the `Equipment`
/// trait, either by implementing `Equipment` itself or by having identically
/// named methods.
///
/// ```ignore
/// delegate_equipment!(AirConditioner, core, CoolingCore);
/// delegate_equipment!(HpCooler, inner, AirConditioner);
/// ```
macro_rules! delegate_equipment_body {
    ($inner:ident) => {
        fn descriptor(&self) -> &hares_types::EquipmentDescriptor {
            self.$inner.descriptor()
        }

        fn ports(&self) -> &[hares_types::PortDeclaration] {
            self.$inner.ports()
        }

        fn writes_only_declared_ports(&self) -> bool {
            self.$inner.writes_only_declared_ports()
        }

        fn electrical_bus_id(&self) -> hares_types::BusId {
            self.$inner.electrical_bus_id()
        }

        fn init(
            &mut self,
            config: &$crate::EquipmentConfig,
            env: &hares_types::EnvironmentState,
        ) -> $crate::Result<()> {
            self.$inner.init(config, env)
        }

        fn set_electrical_service(&mut self, service: hares_types::ElectricalService) {
            self.$inner.set_electrical_service(service)
        }

        fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
            self.$inner.set_duct_step_context(ctx)
        }

        fn validate_electrical_service(
            &self,
            service: hares_types::ElectricalService,
        ) -> $crate::Result<Vec<$crate::ElectricalServiceWarning>> {
            self.$inner.validate_electrical_service(service)
        }

        fn prepare_control(&mut self, env: &hares_types::EnvironmentState) {
            self.$inner.prepare_control(env)
        }

        fn update_control(
            &mut self,
            env: &hares_types::EnvironmentState,
        ) -> hares_types::OperatingMode {
            self.$inner.update_control(env)
        }

        fn step(
            &mut self,
            env: &hares_types::EnvironmentState,
            dt: std::time::Duration,
            ports: &mut hares_types::PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.$inner.step(env, dt, ports)
        }

        fn telemetry(&self) -> &hares_types::Telemetry {
            self.$inner.telemetry()
        }

        fn core_output(&self) -> &hares_types::CoreOutput {
            self.$inner.core_output()
        }

        fn save_state(&self) -> $crate::Result<Vec<u8>> {
            self.$inner.save_state()
        }

        fn load_state(&mut self, state: &[u8]) -> $crate::Result<()> {
            self.$inner.load_state(state)
        }

        fn save_rollback_state(&self) -> $crate::Result<$crate::EquipmentRollback> {
            self.$inner.save_rollback_state()
        }

        fn rollback_state(
            &mut self,
            state: &$crate::EquipmentRollback,
        ) -> $crate::ComponentRollback {
            self.$inner.rollback_state(state)
        }

        fn reset_stochastic_state(&mut self) {
            self.$inner.reset_stochastic_state()
        }

        fn apply_signal(&mut self, signal: &hares_types::ControlSignal) -> $crate::Result<()> {
            self.$inner.apply_signal(signal)
        }

        fn apply_control_unchecked(
            &mut self,
            signal: &hares_types::ControlSignal,
        ) -> $crate::Result<()> {
            self.$inner.apply_control_unchecked(signal)
        }

        fn apply_control(&mut self, signal: &hares_types::ControlSignal) -> $crate::Result<()> {
            self.$inner.apply_control(signal)
        }

        fn validate_signal(&self, signal: &hares_types::ControlSignal) -> $crate::Result<()> {
            self.$inner.validate_signal(signal)
        }

        fn hvac_controller(&self) -> Option<hares_types::ResolvedHvacController> {
            self.$inner.hvac_controller()
        }

        fn prepare_hvac_controller_update(
            &self,
            update: hares_types::HvacControllerUpdate,
        ) -> $crate::Result<hares_types::ResolvedHvacController> {
            self.$inner.prepare_hvac_controller_update(update)
        }

        fn apply_hvac_controller(
            &mut self,
            update: hares_types::HvacControllerUpdate,
        ) -> $crate::Result<bool> {
            self.$inner.apply_hvac_controller(update)
        }

        fn hvac_controller_update_changes(
            &self,
            update: hares_types::HvacControllerUpdate,
            candidate: hares_types::ResolvedHvacController,
        ) -> bool {
            self.$inner
                .hvac_controller_update_changes(update, candidate)
        }

        fn supports_duct_sealing(&self) -> bool {
            self.$inner.supports_duct_sealing()
        }

        fn duct_distribution(&self) -> Option<hares_types::ResolvedDuctDistribution> {
            self.$inner.duct_distribution()
        }

        fn prepare_duct_sealing_update(
            &self,
            update: hares_types::DuctSealingUpdate,
        ) -> $crate::Result<hares_types::ResolvedDuctDistribution> {
            self.$inner.prepare_duct_sealing_update(update)
        }

        fn apply_duct_sealing(
            &mut self,
            update: hares_types::DuctSealingUpdate,
        ) -> $crate::Result<bool> {
            self.$inner.apply_duct_sealing(update)
        }

        fn take_health_counts(&mut self) -> hares_types::EquipmentHealthCounts {
            self.$inner.take_health_counts()
        }

        fn drain_warnings(&mut self, out: &mut Vec<hares_types::Warning>) {
            self.$inner.drain_warnings(out)
        }

        fn rename(&mut self, name: String) {
            self.$inner.rename(name)
        }

        fn set_equipment_id(&mut self, id: hares_types::EquipmentId) -> $crate::Result<()> {
            self.$inner.set_equipment_id(id)
        }

        fn is_initialized(&self) -> bool {
            self.$inner.is_initialized()
        }

        fn mark_initialized(&mut self) {
            self.$inner.mark_initialized()
        }

        fn unmark_initialized(&mut self) {
            self.$inner.unmark_initialized()
        }

        fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
            self.$inner.ideal_target()
        }

        fn ideal_band_targets(&self) -> Option<(hares_types::ZoneId, f64, f64)> {
            self.$inner.ideal_band_targets()
        }

        fn has_multiple_ideal_targets(&self) -> bool {
            self.$inner.has_multiple_ideal_targets()
        }

        fn ideal_targets(&self, out: &mut Vec<$crate::IdealTarget>) {
            self.$inner.ideal_targets(out)
        }

        fn preview_hvac_call(&self, env: &hares_types::EnvironmentState) -> bool {
            self.$inner.preview_hvac_call(env)
        }

        fn preview_effective_ventilation_flow_m3_s(
            &self,
            env: &hares_types::EnvironmentState,
        ) -> Option<$crate::Result<f64>> {
            self.$inner.preview_effective_ventilation_flow_m3_s(env)
        }

        fn ideal_capacity_has_delivery(
            &self,
            env: &hares_types::EnvironmentState,
            target_c: f64,
            solved_capacity_w: f64,
        ) -> bool {
            self.$inner
                .ideal_capacity_has_delivery(env, target_c, solved_capacity_w)
        }

        fn ideal_capacity_has_delivery_for_zone(
            &self,
            env: &hares_types::EnvironmentState,
            zone: hares_types::ZoneId,
            solved: &[$crate::IdealZonePreview],
        ) -> bool {
            self.$inner
                .ideal_capacity_has_delivery_for_zone(env, zone, solved)
        }

        fn ideal_capacities_have_delivery(
            &self,
            env: &hares_types::EnvironmentState,
            solved: &[$crate::IdealZonePreview],
        ) -> bool {
            self.$inner.ideal_capacities_have_delivery(env, solved)
        }

        fn zone_bindings(&self) -> $crate::EquipmentZoneBindings<'_> {
            self.$inner.zone_bindings()
        }

        fn serves_hvac_zone(&self, zone: hares_types::ZoneId) -> bool {
            self.$inner.serves_hvac_zone(zone)
        }

        fn per_zone_thermal_output_w(&self, zone: hares_types::ZoneId) -> Option<f64> {
            self.$inner.per_zone_thermal_output_w(zone)
        }

        fn per_zone_hvac_electric_w(&self, zone: hares_types::ZoneId) -> Option<f64> {
            self.$inner.per_zone_hvac_electric_w(zone)
        }

        fn per_zone_unmet_sensible_w(&self, zone: hares_types::ZoneId) -> Option<(f64, f64)> {
            self.$inner.per_zone_unmet_sensible_w(zone)
        }

        fn per_zone_setpoints_c(&self, zone: hares_types::ZoneId) -> Option<(f64, f64)> {
            self.$inner.per_zone_setpoints_c(zone)
        }

        fn is_dual_mode_hvac(&self) -> bool {
            self.$inner.is_dual_mode_hvac()
        }

        fn declared_end_uses(&self) -> &[hares_types::EndUse] {
            self.$inner.declared_end_uses()
        }

        fn electric_power_for_end_use(&self, end_use: &hares_types::EndUse) -> f64 {
            self.$inner.electric_power_for_end_use(end_use)
        }

        fn refresh_ideal_capacity_staging(&mut self, env: &hares_types::EnvironmentState) {
            self.$inner.refresh_ideal_capacity_staging(env)
        }

        fn hvac_load_fraction(&self) -> Option<f64> {
            self.$inner.hvac_load_fraction()
        }

        fn hvac_load_to_setpoint(&self, time_res_s: i64) -> Option<bool> {
            self.$inner.hvac_load_to_setpoint(time_res_s)
        }

        fn hvac_sequence_rank(&self) -> Option<u32> {
            self.$inner.hvac_sequence_rank()
        }

        fn hvac_sequence_rank_for(&self, axis: hares_types::ThermostatAxis) -> Option<u32> {
            self.$inner.hvac_sequence_rank_for(axis)
        }

        fn hvac_is_backup(&self) -> bool {
            self.$inner.hvac_is_backup()
        }

        fn set_sequential_allocation_mode(&mut self, enabled: bool) {
            self.$inner.set_sequential_allocation_mode(enabled)
        }

        fn compressor_pair_id(&self) -> Option<&str> {
            self.$inner.compressor_pair_id()
        }

        fn last_compressor_rtf(&self) -> f64 {
            self.$inner.last_compressor_rtf()
        }

        fn cooling_min_oat_c(&self) -> Option<f64> {
            self.$inner.cooling_min_oat_c()
        }

        fn crankcase_threshold_c(&self) -> Option<f64> {
            self.$inner.crankcase_threshold_c()
        }

        fn set_companion_compressor_rtf(&mut self, rtf: f64) {
            self.$inner.set_companion_compressor_rtf(rtf)
        }

        fn shared_design_airflow_m3_s(&self) -> Option<f64> {
            self.$inner.shared_design_airflow_m3_s()
        }

        fn set_shared_design_airflow_m3_s(&mut self, airflow_m3_s: f64) {
            self.$inner.set_shared_design_airflow_m3_s(airflow_m3_s)
        }

        fn shared_airflow_info(&self) -> Option<$crate::SharedAirflowInfo> {
            self.$inner.shared_airflow_info()
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            self.$inner.resolved_parameters()
        }

        fn update_der(&mut self, update: &$crate::DerUpdate) -> $crate::Result<bool> {
            self.$inner.update_der(update)
        }

        fn resolved_der(&self) -> Option<$crate::ResolvedDer1547> {
            self.$inner.resolved_der()
        }

        fn inverter_capacity_va(&self) -> Option<f64> {
            self.$inner.inverter_capacity_va()
        }

        fn island_source_available(&self) -> bool {
            self.$inner.island_source_available()
        }

        fn backed_buses(&self) -> Option<&[hares_types::BusId]> {
            self.$inner.backed_buses()
        }

        fn is_island_source_capable(&self) -> bool {
            self.$inner.is_island_source_capable()
        }

        fn available_island_discharge_w(
            &self,
            env: &hares_types::EnvironmentState,
            dt: std::time::Duration,
        ) -> Option<f64> {
            self.$inner.available_island_discharge_w(env, dt)
        }

        fn supports_bidirectional_power(&self) -> bool {
            self.$inner.supports_bidirectional_power()
        }

        fn bypass_mode(&self) -> bool {
            self.$inner.bypass_mode()
        }

        fn island_transfer(&self) -> hares_types::IslandTransfer {
            self.$inner.island_transfer()
        }

        fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
            self.$inner.resolved_zip()
        }

        fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
            self.$inner.thermostat_band_class()
        }

        fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
            self.$inner.thermostat_axes()
        }

        fn thermostat_setpoint_state(&self) -> Option<$crate::ThermostatSetpointState> {
            self.$inner.thermostat_setpoint_state()
        }

        fn thermostat_setpoint_state_for_zone(
            &self,
            zone: hares_types::ZoneId,
        ) -> Option<$crate::ThermostatSetpointState> {
            self.$inner.thermostat_setpoint_state_for_zone(zone)
        }

        fn nominal_electric_draw_w(&self) -> Option<f64> {
            self.$inner.nominal_electric_draw_w()
        }

        fn pv_orientations(&self) -> Vec<$crate::pv::PvOrientation> {
            self.$inner.pv_orientations()
        }

        fn pv_roof_attachments(&self) -> Vec<(u32, f64)> {
            self.$inner.pv_roof_attachments()
        }

        fn has_integrated_dc_pv(&self) -> bool {
            self.$inner.has_integrated_dc_pv()
        }

        fn has_active_discharge_leg(&self) -> bool {
            self.$inner.has_active_discharge_leg()
        }

        fn prepare_site_pv(
            &mut self,
            env: &hares_types::EnvironmentState,
            dt: std::time::Duration,
        ) -> $crate::Result<()> {
            self.$inner.prepare_site_pv(env, dt)
        }

        fn prepared_pv_availability_w(&self) -> Option<f64> {
            self.$inner.prepared_pv_availability_w()
        }

        fn prepared_pv_shared_ac_w(&self) -> Option<f64> {
            self.$inner.prepared_pv_shared_ac_w()
        }

        fn prepared_pv_harvest_ac_w(&self) -> Option<f64> {
            self.$inner.prepared_pv_harvest_ac_w()
        }

        fn set_site_export_allowances(
            &mut self,
            allowances: $crate::EquipmentSiteExportAllowances,
        ) -> $crate::Result<()> {
            self.$inner.set_site_export_allowances(allowances)
        }

        fn power_attribution(&self) -> Option<$crate::EquipmentPowerAttribution> {
            self.$inner.power_attribution()
        }

        fn pv_generation_ac_w(&self) -> Option<f64> {
            self.$inner.pv_generation_ac_w()
        }

        fn ev_connection_state(&self) -> Option<hares_types::EvConnectionState> {
            self.$inner.ev_connection_state()
        }

        fn aux_strip_power_and_rating_w(&self) -> Option<(f64, f64)> {
            self.$inner.aux_strip_power_and_rating_w()
        }

        fn publishes_declared_telemetry_columns(&self) -> bool {
            self.$inner.publishes_declared_telemetry_columns()
        }

        fn is_host_equipment(&self) -> bool {
            self.$inner.is_host_equipment()
        }

        fn take_pending_error(&mut self) -> Option<hares_types::HaresError> {
            self.$inner.take_pending_error()
        }

        fn usage_group(&self) -> Option<hares_types::UsageGroup> {
            self.$inner.usage_group()
        }

        fn stored_energy_j(&self) -> Option<f64> {
            self.$inner.stored_energy_j()
        }

        fn capture_continuity_state(&self) -> Option<$crate::EquipmentContinuityState> {
            self.$inner.capture_continuity_state()
        }

        fn apply_continuity_state(
            &mut self,
            state: &$crate::EquipmentContinuityState,
        ) -> $crate::Result<()> {
            self.$inner.apply_continuity_state(state)
        }

        fn drain_command_signals(&mut self) -> Vec<(String, hares_types::ControlSignal)> {
            self.$inner.drain_command_signals()
        }

        fn ambient_location(&self) -> Option<hares_types::AmbientLocation> {
            self.$inner.ambient_location()
        }

        fn actor_seed(&self) -> Option<$crate::ActorSeed> {
            self.$inner.actor_seed()
        }

        fn pack_preconditioning(&self) -> Option<$crate::PackPreconditioning> {
            self.$inner.pack_preconditioning()
        }

        fn uses_rng_stream(&self) -> bool {
            self.$inner.uses_rng_stream()
        }

        fn reseed(&mut self, seed: [u8; 32]) -> $crate::Result<()> {
            self.$inner.reseed(seed)
        }

        fn rng_stream_state(&self) -> Option<hares_types::rng::RngStreamState> {
            self.$inner.rng_stream_state()
        }

        fn ventilation_roster_physics(&self) -> Option<$crate::VentilationRosterPhysics> {
            self.$inner.ventilation_roster_physics()
        }

        fn effective_ventilation_effectiveness(&self) -> Option<(f64, f64)> {
            self.$inner.effective_ventilation_effectiveness()
        }

        fn effective_ventilation_flow_m3_s(&self) -> Option<f64> {
            self.$inner.effective_ventilation_flow_m3_s()
        }

        fn declared_ventilation_flow_m3_s(&self) -> Option<f64> {
            self.$inner.declared_ventilation_flow_m3_s()
        }

        fn expected_mean_power_w(&self) -> Option<$crate::ExpectedMeanPower> {
            self.$inner.expected_mean_power_w()
        }

        fn set_charging_curve_lut(
            &mut self,
            lut: Option<$crate::ndinterp::RegularGridInterpolator>,
        ) -> $crate::Result<()> {
            self.$inner.set_charging_curve_lut(lut)
        }

        fn set_ocv_table(&mut self, table: $crate::battery::OcvTable) -> $crate::Result<()> {
            self.$inner.set_ocv_table(table)
        }

        fn set_u_neg_table(&mut self, table: $crate::battery::UNegTable) -> $crate::Result<()> {
            self.$inner.set_u_neg_table(table)
        }

        fn reset_ocv_table(&mut self) -> $crate::Result<()> {
            self.$inner.reset_ocv_table()
        }

        fn reset_u_neg_table(&mut self) -> $crate::Result<()> {
            self.$inner.reset_u_neg_table()
        }

        fn has_charging_curve_lut(&self) -> bool {
            self.$inner.has_charging_curve_lut()
        }

        fn has_custom_ocv_table(&self) -> bool {
            self.$inner.has_custom_ocv_table()
        }

        fn has_custom_u_neg_table(&self) -> bool {
            self.$inner.has_custom_u_neg_table()
        }

        fn ocv_source(&self) -> Option<&str> {
            self.$inner.ocv_source()
        }

        fn provenance_lines(&self) -> Vec<String> {
            self.$inner.provenance_lines()
        }

        fn schedule_column_indices(&self) -> Vec<usize> {
            self.$inner.schedule_column_indices()
        }

        fn wet_appliance_schedule_info(&self) -> Option<hares_types::WetApplianceScheduleInfo> {
            self.$inner.wet_appliance_schedule_info()
        }

        fn water_heater_schedule_info(&self) -> Option<hares_types::WaterHeaterScheduleInfo> {
            self.$inner.water_heater_schedule_info()
        }

        fn remap_schedule_columns(
            &mut self,
            remaps: &[hares_types::ScheduleColumnRemap],
        ) -> $crate::Result<bool> {
            self.$inner.remap_schedule_columns(remaps)
        }
    };
}

macro_rules! delegate_equipment {
    ($outer:ty, $inner:ident, $inner_ty:ty) => {
        impl $crate::Equipment for $outer {
            delegate_equipment_body!($inner);

            fn checkpoint_version() -> u32 {
                <$inner_ty as $crate::Equipment>::checkpoint_version()
            }
        }
    };
}
