use std::collections::HashMap;

#[path = "../../../tests/support/cz2a_geometry.rs"]
mod cz2a_geometry;
use cz2a_geometry::*;

use chrono::{FixedOffset, TimeZone};
use hares_equipment::hvac::cooling_config::{
    CentralAirConditionerConfig, DehumidifierConfig, RoomAcConfig,
};
use hares_equipment::hvac::heat_pump_config::{HeatPumpCommonConfig, HeatPumpConfig};
use hares_equipment::hvac::heating_config::{
    ElectricBaseboardConfig, ElectricBoilerConfig, ElectricFurnaceConfig, GasBoilerConfig,
    GasFurnaceConfig, IdealHvacConfig,
};
use hares_equipment::water_heater::wh_config::{
    ElectricResistanceWaterHeaterConfig, GasWaterHeaterConfig, HeatPumpWaterHeaterConfig,
    TanklessWaterHeaterConfig,
};
use hares_equipment::{
    BatteryConfig, DcPvConfig, DefrostConfig, DuctConfig, EquipmentConfig, EquipmentRegistry,
    EquipmentTypedConfig, EvConfig, GeneratorConfig, HvacSetpointConfig, PvBifacialConfig,
    PvConfig, PvIamConfig, PvInverterModelConfig, PvMountLocation, PvShadingConfig,
    VentilationConfig,
};
use hares_types::{
    BoundaryPolicy, EnvironmentState, EvDriverMode, FuelType, GridState, IslandTransfer,
    ScheduleSourceConfig, SurfaceIrradiance, WeatherState, ZoneId, ZoneState,
};

fn sample_duct_config() -> DuctConfig {
    DuctConfig {
        dse_heat: Some(0.92),
        dse_cool: Some(0.89),
        airflow_m3_s_per_w: Some(5.0e-5),
        duct_zone_id: Some(2),
        duct_house_volume_m3: Some(425.0),
        duct_supply_leakage_frac: Some(0.08),
        duct_supply_area_m2: Some(12.0),
        duct_supply_r_m2_k_w: Some(2.5),
        duct_supply_ua_w_k: Some(3.5),
        duct_return_leakage_frac: Some(0.05),
        duct_return_area_m2: Some(9.0),
        duct_return_r_m2_k_w: Some(1.8),
        duct_return_ua_w_k: Some(2.25),
        duct_zone_type: Some("attic_vented".to_string()),
        duct_latitude_deg: Some(40.01),
        duct_longitude_deg: Some(-105.27),
    }
}

fn sample_gas_furnace_config() -> GasFurnaceConfig {
    GasFurnaceConfig {
        design_airflow_m3_s: None,
        equipment_id: Some(1),
        zone_id: Some(1),
        capacity_w: 15_000.0,
        afue: 0.92,
        fuel_type: FuelType::Gas,
        fraction_load_served: Some(1.0),
        fan_power_w: Some(450.0),
        fan_power_w_per_m3_s: Some(1_059.4404287885),
        number_of_speeds: 2,
        ducts: sample_duct_config(),
        stage_heating_capacities_w: None,
        stage_heating_eirs: None,
        setpoint: HvacSetpointConfig::default(),
    }
}

fn sample_electric_furnace_config() -> ElectricFurnaceConfig {
    ElectricFurnaceConfig {
        design_airflow_m3_s: None,
        equipment_id: Some(2),
        zone_id: Some(1),
        capacity_w: 12_000.0,
        eir: 1.0,
        fraction_load_served: Some(1.0),
        fan_power_w: Some(350.0),
        fan_power_w_per_m3_s: Some(794.4963859094),
        number_of_speeds: 1,
        ducts: sample_duct_config(),
        setpoint: HvacSetpointConfig::default(),
        secondary_pf: None,
    }
}

fn sample_gas_boiler_config() -> GasBoilerConfig {
    GasBoilerConfig {
        equipment_id: Some(3),
        zone_id: Some(1),
        loop_id: Some(1),
        capacity_w: 18_000.0,
        afue: 0.88,
        fuel_type: FuelType::Gas,
        fraction_load_served: Some(1.0),
        flow_rate_kg_s: 0.6,
        return_temp_c: 70.0,
        fluid_type: hares_types::FluidType::Water,
        fan_power_w: Some(80.0),
        number_of_speeds: 1,
        setpoint: HvacSetpointConfig::default(),
        condensing: false,
        flue_loss_fraction: 0.9,
    }
}

fn sample_electric_boiler_config() -> ElectricBoilerConfig {
    ElectricBoilerConfig {
        equipment_id: Some(4),
        zone_id: Some(1),
        loop_id: Some(1),
        capacity_w: 18_000.0,
        eir: 1.0,
        fraction_load_served: Some(1.0),
        flow_rate_kg_s: 0.6,
        return_temp_c: 45.0,
        fluid_type: hares_types::FluidType::Water,
        fan_power_w: Some(80.0),
        number_of_speeds: 1,
        setpoint: HvacSetpointConfig::default(),
        secondary_pf: None,
    }
}

fn sample_electric_baseboard_config() -> ElectricBaseboardConfig {
    ElectricBaseboardConfig {
        equipment_id: Some(5),
        zone_id: Some(1),
        capacity_w: 4_500.0,
        eir: 1.0,
        fraction_load_served: Some(1.0),
        setpoint: HvacSetpointConfig::default(),
    }
}

fn sample_ideal_hvac_config() -> IdealHvacConfig {
    IdealHvacConfig {
        equipment_id: Some(6),
        zone_id: Some(1),
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: Some(26.0),
            ..Default::default()
        },
        deadband_c: Some(1.0),
        n_speeds: Some(1),
        ideal_capacity_mode: None,
        heating_capacity_w: Some(12_000.0),
        cooling_capacity_w: Some(12_000.0),
        shr: Some(0.75),
        fraction_heating_load_served: Some(1.0),
        fraction_cooling_load_served: Some(1.0),
        rated_fan_power_w: None,
        rated_eir: Some(1.0),
        capacity_min_w: None,
        fuel_type: None,
        capacity_biquadratic_coeffs: None,
        eir_biquadratic_coeffs: None,
    }
}

fn sample_central_ac_config() -> CentralAirConditionerConfig {
    let mut duct = sample_duct_config();
    duct.airflow_m3_s_per_w = None;
    CentralAirConditionerConfig {
        design_airflow_m3_s: None,
        plf_cd: None,
        speed_control_mode: None,
        equipment_id: Some(7),
        zone_id: Some(1),
        capacity_w: 12_000.0,
        eir: 3.412_141_633 / 16.0,
        shr: Some(0.74),
        number_of_speeds: 2,
        stage_capacities_w: Some(vec![6_000.0, 12_000.0]),
        stage_eirs: Some(vec![0.28, 0.24]),
        stage_shrs: Some(vec![0.78, 0.74]),
        fan_power_w: Some(320.0),
        fan_power_w_per_cfm: None,
        setpoint: HvacSetpointConfig {
            cooling_setpoint_c: Some(26.0),
            heating_setpoint_c: Some(18.0),
            ..Default::default()
        },
        hysteresis_c: Some(1.0),
        airflow_m3_s_per_w: Some(5.3678384759785085e-5),
        fraction_load_served: Some(1.0),
        duct,
        system_type: Some("split".to_string()),
        startup_cd: Some(0.15),
        crankcase_heater_w: None,
        crankcase_heater_threshold_c: None,
        crankcase_capacity_curve_coeffs: None,
        biquadratic_x1_min: Some(12.0),
        biquadratic_x1_max: Some(24.0),
        biquadratic_x2_min: Some(18.0),
        biquadratic_x2_max: Some(46.0),
        ff_min: Some(0.6),
        ff_max: Some(1.2),
        plf_min: Some(0.7),
        plf_max: Some(1.0),
        capacity_biquadratic_coeffs: Some("[[1.0,0,0,0,0,0],[1.1,0,0,0,0,0]]".to_string()),
        eir_biquadratic_coeffs: Some("[[0.3,0,0,0,0,0],[0.25,0,0,0,0,0]]".to_string()),
        eir_plr_coefficients: Some("[0.72,0.28,0,0.8,0.2,0]".to_string()),
        cap_ff_coeffs: Some("[[0.9,0.1,0],[1.0,0,0]]".to_string()),
        eir_ff_coeffs: Some("[[1.0,0,0],[0.95,0.05,0]]".to_string()),
        charge_defect_ratio: None,
        min_oat_compressor_cooling_c: None,
        economizer: None,
        curves: None,
        secondary_pf: None,
    }
}

fn sample_room_ac_config() -> RoomAcConfig {
    RoomAcConfig {
        design_airflow_m3_s: None,
        fan_power_w_per_m3_s: None,
        plf_cd: None,
        equipment_id: Some(8),
        zone_id: Some(1),
        capacity_w: 3_500.0,
        eir: 3.412_141_633 / 10.0,
        setpoint: HvacSetpointConfig {
            cooling_setpoint_c: Some(26.0),
            heating_setpoint_c: Some(18.0),
            ..Default::default()
        },
        hysteresis_c: Some(1.0),
        airflow_m3_s_per_w: Some(4.294270780782807e-5),
        fraction_load_served: Some(0.6),
        biquadratic_x1_min: Some(10.0),
        biquadratic_x1_max: Some(25.0),
        biquadratic_x2_min: Some(18.0),
        biquadratic_x2_max: Some(46.0),
        ff_min: Some(0.6),
        ff_max: Some(1.2),
        plf_min: Some(0.7),
        plf_max: Some(1.0),
        shr: None,
        startup_cd: None,
        crankcase_heater_w: None,
        crankcase_heater_threshold_c: None,
        crankcase_capacity_curve_coeffs: None,
        min_oat_compressor_cooling_c: None,
        curves: None,
        secondary_pf: None,
    }
}

fn sample_heat_pump_config() -> HeatPumpConfig {
    let mut duct = sample_duct_config();
    duct.airflow_m3_s_per_w = None;
    HeatPumpConfig {
        common: HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: Some(9),
            zone_id: Some(1),
            heating_capacity_w: Some(12_000.0),
            heating_eir: Some(3.412_141_633 / 9.5),
            stage_heating_capacities_w: Some(vec![6_000.0, 12_000.0]),
            stage_heating_eirs: Some(vec![0.34, 0.28]),
            backup_fuel: Some(FuelType::Electric),
            backup_capacity_w: Some(5_000.0),
            backup_eir: Some(1.0),
            fraction_heating_load_served: Some(1.0),
            cooling_capacity_w: Some(12_000.0),
            cooling_eir: Some(3.412_141_633 / 16.0),
            stage_cooling_capacities_w: Some(vec![6_000.0, 12_000.0]),
            stage_cooling_eirs: Some(vec![0.28, 0.24]),
            fraction_cooling_load_served: Some(1.0),
            number_of_speeds: 2,
            is_mini_split: false,
            shr: Some(0.75),
            fan_power_w: Some(320.0),
            fan_power_w_per_cfm: None,
            airflow_m3_s_per_w: Some(5.3678384759785085e-5),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            hysteresis_c: Some(1.0),
            duct,
            biquadratic_x1_min: Some(12.0),
            biquadratic_x1_max: Some(24.0),
            biquadratic_x2_min: Some(18.0),
            biquadratic_x2_max: Some(46.0),
            ff_min: Some(0.6),
            ff_max: Some(1.2),
            plf_min: Some(0.7),
            plf_max: Some(1.0),
            capacity_biquadratic_coeffs: Some("[[1.0,0,0,0,0,0],[1.1,0,0,0,0,0]]".to_string()),
            eir_biquadratic_coeffs: Some("[[0.3,0,0,0,0,0],[0.25,0,0,0,0,0]]".to_string()),
            eir_plr_coefficients: Some("[0.72,0.28,0,0.8,0.2,0]".to_string()),
            cap_ff_coeffs: Some("[[0.9,0.1,0],[1.0,0,0]]".to_string()),
            eir_ff_coeffs: Some("[[1.0,0,0],[0.95,0.05,0]]".to_string()),
            min_compressor_fraction: None,
            eir_part_load_benefit: None,
            er_stages: 1,
            charge_defect_ratio: None,
            ..Default::default()
        },
        hp_lockout_temp_c: None,
        er_lockout_temp_c: None,
        max_oat_supplemental_c: None,
        er_setpoint_offset_c: None,
        er_hard_lockout_time_s: None,
        er_soft_lockout_time_s: None,
        heating_shr: None,
        capacity_ratio_at_17f: None,
        heating_capacity_retention_fraction: None,
        heating_capacity_retention_temp_c: None,
        defrost: DefrostConfig::default(),
        reject_unknown_keys: hares_equipment::RejectUnknownKeys,
        crankcase_capacity_curve_coeffs: None,
        crankcase_heater_threshold_c: None,
        crankcase_heater_w: None,
    }
}

fn sample_dehumidifier_config() -> DehumidifierConfig {
    DehumidifierConfig {
        equipment_id: Some(10),
        zone_id: Some(1),
        capacity_liters_per_day: Some(25.0),
        energy_factor: Some(2.0),
        integrated_energy_factor: Some(2.4),
        dehumidifier_type: None,
        fraction_served: Some(1.0),
        target_rh: Some(0.50),
        part_load_curve_coeffs: None,
        plf_min: None,
        off_cycle_parasitic_load_w: None,
        min_operating_temp_c: None,
        max_operating_temp_c: None,
    }
}

fn sample_gas_water_heater_config() -> GasWaterHeaterConfig {
    GasWaterHeaterConfig {
        fan_power_w: None,
        equipment_id: Some(11),
        zone_id: Some(1),
        loop_id: Some(1),
        fuel_type: FuelType::Gas,
        tank_volume_m3: Some(0.19),
        tank_height_m: Some(1.4),
        energy_factor: Some(0.82),
        uniform_energy_factor: Some(0.84),
        heating_capacity_w: Some(11_000.0),
        ua_w_per_k: Some(3.0),
        setpoint_c: Some(51.67),
        deadband_c: None,
        max_tank_temp_c: None,
        initial_tank_temp_c: None,
        tank_nodes: None,
        avg_water_draw_l_per_day: Some(220.0),
        draw_flow_rate_kg_s: None,
        draw_flow_rate_source: Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 7,
            boundary: BoundaryPolicy::Clamp,
        }),
        mains_temp_c_source: Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 2,
            boundary: BoundaryPolicy::Clamp,
        }),
        appliance_draw_flow_rate_source: None,
        pilot_power_w: Some(5.0),
        flue_loss_fraction: Some(0.12),
        skin_loss_fraction: None,
        ignition_type: None,
        performance_adjustment: Some(0.92),
        zone_type: Some("conditioned".to_string()),
        first_hour_rating_m3: Some(0.20),
        jacket_r_value_m2_k_w: None,
        conversion_efficiency: None,
        fixture_delivery_temp_c: None,
        hot_draw_temp_c: None,
        pilot_fraction_to_tank: None,
    }
}

fn sample_electric_resistance_water_heater_config() -> ElectricResistanceWaterHeaterConfig {
    ElectricResistanceWaterHeaterConfig {
        equipment_id: Some(12),
        zone_id: Some(1),
        loop_id: Some(1),
        tank_volume_m3: Some(0.19),
        tank_height_m: Some(1.4),
        energy_factor: Some(0.92),
        uniform_energy_factor: Some(0.94),
        heating_capacity_w: Some(4_500.0),
        ua_w_per_k: Some(3.0),
        setpoint_c: Some(51.67),
        deadband_c: None,
        max_tank_temp_c: None,
        initial_tank_temp_c: None,
        tank_nodes: None,
        avg_water_draw_l_per_day: Some(220.0),
        draw_flow_rate_kg_s: None,
        draw_flow_rate_source: Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 7,
            boundary: BoundaryPolicy::Clamp,
        }),
        mains_temp_c_source: Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 2,
            boundary: BoundaryPolicy::Clamp,
        }),
        appliance_draw_flow_rate_source: None,
        performance_adjustment: Some(0.95),
        zone_type: Some("conditioned".to_string()),
        first_hour_rating_m3: Some(0.20),
        element_power_w: Some(4_500.0),
        element_priority_mode: None,
        max_setpoint_ramp_rate_c_per_min: None,
        max_combined_power_w: None,
        jacket_r_value_m2_k_w: None,
        fixture_delivery_temp_c: None,
        hot_draw_temp_c: None,
        branch_circuit: None,
    }
}

fn sample_tankless_water_heater_config() -> TanklessWaterHeaterConfig {
    TanklessWaterHeaterConfig {
        equipment_id: Some(13),
        zone_id: Some(1),
        loop_id: Some(1),
        fuel_type: FuelType::Gas,
        energy_factor: Some(0.82),
        uniform_energy_factor: Some(0.84),
        heating_capacity_w: Some(20_000.0),
        setpoint_c: Some(51.67),
        parasitic_power_w: Some(5.0),
        performance_adjustment: Some(0.92),
        inlet_temp_c: None,
        draw_flow_rate_kg_s: None,
        draw_flow_rate_source: Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 7,
            boundary: BoundaryPolicy::Clamp,
        }),
        mains_temp_c_source: Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 2,
            boundary: BoundaryPolicy::Clamp,
        }),
        appliance_draw_flow_rate_source: None,
        avg_water_draw_l_per_day: Some(220.0),
        zone_type: None,
        min_flow_kg_s: None,
        min_flow_gpm: None,
        fixture_delivery_temp_c: None,
    }
}

fn sample_heat_pump_water_heater_config() -> HeatPumpWaterHeaterConfig {
    HeatPumpWaterHeaterConfig {
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        equipment_id: Some(14),
        zone_id: Some(1),
        loop_id: Some(1),
        tank_volume_m3: Some(0.24),
        tank_height_m: Some(1.5),
        cop: Some(3.5),
        backup_element_power_w: Some(4_500.0),
        ua_w_per_k: Some(2.5),
        setpoint_c: Some(51.67),
        deadband_c: None,
        max_tank_temp_c: None,
        initial_tank_temp_c: None,
        tank_nodes: None,
        tempering_valve_setpoint_c: Some(51.67),
        avg_water_draw_l_per_day: Some(220.0),
        draw_flow_rate_kg_s: None,
        appliance_draw_flow_rate_source: None,
        compressor_power_w: None,
        backup_enable_offset_c: None,
        min_ambient_temp_c: None,
        max_ambient_temp_c: None,
        min_on_time_s: None,
        min_off_time_s: None,
        hp_only_mode: None,
        element_hp_control_mode: None,
        fan_power_w: None,
        parasitic_power_w: None,
        backup_efficiency: None,
        shr: None,
        lost_heat_fraction: None,
        wall_heat_fraction: None,
        capacity_biquadratic_coeffs: None,
        cop_biquadratic_coeffs: None,
        cop_curve_is_normalized: None,
        performance_adjustment: Some(0.92),
        zone_type: Some("conditioned".to_string()),
        first_hour_rating_m3: Some(0.20),
        jacket_r_value_m2_k_w: None,
        fixture_delivery_temp_c: None,
        low_power_hpwh: None,
        uniform_energy_factor: None,
    }
}

fn sample_battery_config() -> BatteryConfig {
    BatteryConfig {
        backed_buses: None,
        equipment_id: Some(15),
        zone_id: Some(1),
        capacity_j: 48600000.0,
        max_charge_w: 5000.0,
        max_discharge_w: 5000.0,
        n_series: Some(96),
        n_parallel: Some(1),
        ah_cell: Some(50.0),
        v_cell: Some(3.7),
        cell_resistance_ohm: Some(0.005),
        pack_voltage_v: Some(350.0),
        chemistry: Some("NMC".to_string()),
        standby_power_w: Some(5.0),
        self_discharge_pct_per_day: Some(0.05),
        min_soc: Some(0.1),
        max_soc: Some(0.9),
        initial_soc: Some(0.5),
        initial_cell_temp_c: None,
        import_limit_w: Some(7_000.0),
        export_limit_w: Some(5_000.0),
        dc_pv: None,
        inverter_ac_limit_w: None,
        dc_dc_efficiency: None,
        heater_power_w: Some(250.0),
        heater_threshold_c: Some(0.0),
        min_discharge_temp_c: Some(-10.0),
        full_power_temp_c: Some(20.0),
        min_charge_temp_c: Some(0.0),
        cell_thermal_mass_j_per_k: Some(20_000.0),
        cell_ua_w_per_k: Some(4.0),
        inverter_efficiency: Some(0.92),
        charge_efficiency: Some(0.95),
        discharge_efficiency: Some(0.94),
        bms_mode: None,
        grid_export_rule: None,
        power_factor: None,
        inverter_capacity_va: None,
        grid_forming: Some(true),
        min_dwell_steps: 0,
        der_1547: None,
        bypass_mode: false,
        pass_through_limit_w: None,
        bypass_efficiency: None,
        bypass_charge_limit_w: None,
        island_transfer: IslandTransfer::StepLag,
    }
}

fn sample_ev_config() -> EvConfig {
    EvConfig {
        equipment_id: Some(16),
        capacity_j: 270000000.0,
        charging_level: Some("L2".to_string()),
        max_charging_power_w: 11500.0,
        charging_efficiency: Some(0.9),
        l1_current_a: Some(12.0),
        l1_voltage_v: Some(120.0),
        soc_max: Some(0.9),
        initial_soc: Some(0.5),
        battery_temp_c: Some(20.0),
        min_charge_temp_c: Some(0.0),
        full_power_temp_c: Some(10.0),
        heater_power_w: Some(0.0),
        heater_threshold_c: Some(0.0),
        thermal_mass_j_per_k: Some(20_000.0),
        ua_w_per_k: Some(4.0),
        n_series: Some(96),
        n_parallel: Some(43),
        cell_resistance_ohm: Some(0.005),
        v2l_enabled: Some(false),
        v2l_soc_reserve: Some(0.2),
        v2l_max_discharge_w: Some(3000.0),
        v2g_enabled: Some(false),
        v2g_soc_reserve: Some(0.3),
        v2g_max_discharge_w: Some(5000.0),
        chemistry: Some("NMC".to_string()),
        fuel_economy_j_per_m: Some(0.325 * 3.6e6 / 1609.344),
        ready_soc: Some(0.8),
        charging_strategy: None,
        plug_in_policy: None,
        power_limit_w: Some(11500.0),
        initial_connection_state: None,
        driver_mode: None,
        power_factor: None,
        charger_capacity_va: None,
        cc_cv_transition_soc: None,
        charging_priority: None,
        discharge_respects_deadline: true,
        der_1547: None,
    }
}

fn sample_pv_config() -> PvConfig {
    PvConfig {
        equipment_id: Some(17),
        zone_id: Some(1),
        capacity_w: 5000.0,
        tilt_deg: Some(30.0),
        azimuth_deg: Some(180.0),
        mount_location: hares_equipment::PvMountLocation::Roof,
        attached_boundary_id: None,
        module_type: Some("standard".to_string()),
        noct_c: Some(45.0),
        array_type: None,
        system_losses_fraction: Some(0.14),
        inverter_efficiency: Some(0.96),
        inverter_capacity_w: Some(5500.0),
        inverter_capacity_va: None,
        power_factor: Some(1.0),
        surface_resolution_deg: Some(5.0),
        sam_lut_path: None,
        soiling: None,
        shading: Some(PvShadingConfig::Horizon {
            points: vec![(150.0, 20.0), (210.0, 35.0)],
            sky_view_factor: None,
            ground_view_factor: None,
        }),
        arrays: None,
        der_1547: None,
        export_limit_w: None,
        iam: None,
        inverter_model: None,
        bifacial: None,
    }
}

fn sample_generator_config() -> GeneratorConfig {
    GeneratorConfig {
        equipment_id: Some(18),
        zone_id: Some(1),
        fuel_type: Some(FuelType::Gas),
        rated_power_w: 10000.0,
        eta_electric: Some(0.32),
        eta_thermal: Some(0.45),
        eta_jacket_water: None,
        eta_lube_oil: None,
        eta_exhaust: None,
        // A curve config without points is a typed error (the hardcoded
        // fallback curve is gone), so the sample carries explicit points.
        efficiency_curve_points: Some(vec![
            hares_equipment::GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.0,
                efficiency_ratio: 0.0,
            },
            hares_equipment::GeneratorEfficiencyCurvePoint {
                capacity_ratio: 1.0,
                efficiency_ratio: 1.0,
            },
        ]),
        efficiency_type: None,
        delta_w_per_s: Some(1000.0),
        capacity_min_w: Some(2000.0),
        grid_import_limit_w: Some(0.0),
        export_limit_w: Some(10000.0),
        loop_id: Some(1),
        flow_rate_kg_s: Some(0.5),
        supply_temp_c: Some(60.0),
        return_temp_c: Some(40.0),
        inverter_efficiency: None,
        stack_temp_c: None,
        stack_cooler_r0: None,
        stack_cooler_r1: None,
        stack_cooler_r2: None,
        stack_cooler_r3: None,
        stack_nominal_temp_c: None,
        heat_rec_max_temp_c: None,
        no_load_fuel_fraction: None,
        grid_forming: None,
        standby_mode: None,
        parasitic_fraction: None,
    }
}

fn sample_ventilation_config() -> VentilationConfig {
    VentilationConfig {
        equipment_id: Some(19),
        zone_id: Some(1),
        flow_rate_m3_s: 0.05,
        fan_power_w: Some(60.0),
        supply_fan_power_w: None,
        exhaust_fan_power_w: None,
        sensible_effectiveness: Some(0.75),
        latent_effectiveness: Some(0.20),
        bypass_temp_min_c: Some(18.0),
        bypass_temp_max_c: Some(24.0),
        bypass_indoor_min_temp_c: Some(20.0),
        defrost_temp_c: Some(-5.0),
        defrost_initial_time_fraction: Some(0.0),
        defrost_time_increase_rate_per_k: Some(0.05),
        ventilation_type: Some("hrv".to_string()),
        balanced: Some(true),
        hours_in_operation: Some(12.0),
    }
}

fn sample_env() -> EnvironmentState {
    let mut env = EnvironmentState {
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
            outdoor_wet_bulb_c: 6.0,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 12.0,
            sky_temp_c: 8.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![SurfaceIrradiance {
                surface_id: 300_018_000,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 180.0,
            mains_temp_c: 15.0,
            rainfall_m: 0.0,
            ground_albedo: 0.2,
            ground_t_mean_c: 10.0,
            ground_t_amplitude_c: 0.0,
            ground_phase_day: 35.0,
            day_of_year: 1.0,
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
        equipment_telemetry: HashMap::new(),
        equipment_core: HashMap::new(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: chrono::Duration::minutes(1),
        price_signal: Default::default(),
        electrical: Default::default(),
    };
    // A schedule payload the sources' column reads resolve against: a
    // configured source's read failure is corrupt input, not the absence of
    // a source, so the smoke env carries the payload the samples' configs
    // declare columns into.
    let mut schedule_update = hares_types::DomainUpdate::empty(hares_types::SCHEDULE_DOMAIN_ID);
    schedule_update.custom_payload = Some(vec![0.5; 8]);
    env.domains.schedule.set_from(&schedule_update);
    env
}
fn assert_round_trip<T>(cfg: T)
where
    T: EquipmentTypedConfig + PartialEq + Clone + std::fmt::Debug,
{
    let serialized = serde_json::to_value(&cfg).unwrap();
    let deserialized: T = serde_json::from_value(serialized).unwrap();
    assert_eq!(cfg, deserialized);
}

fn assert_deny_unknown<T>(cfg: T)
where
    T: EquipmentTypedConfig,
{
    let mut value = serde_json::to_value(&cfg).unwrap();
    value["nonexistent_key"] = serde_json::json!(42.0);
    assert!(serde_json::from_value::<T>(value).is_err());
}

fn assert_toml_round_trip<T>(cfg: T)
where
    T: EquipmentTypedConfig + PartialEq + Clone + std::fmt::Debug,
{
    let serialized = toml::to_string(&cfg).unwrap();
    let deserialized: T = toml::from_str(&serialized).unwrap();
    assert_eq!(cfg, deserialized);
}

fn assert_toml_deny_unknown<T>(cfg: T)
where
    T: EquipmentTypedConfig,
{
    let serialized = toml::to_string(&cfg).unwrap();
    let mut value: toml::Value = toml::from_str(&serialized).unwrap();
    if let toml::Value::Table(ref mut table) = value {
        table.insert("nonexistent_key".to_string(), toml::Value::Integer(42));
    }
    let modified = toml::to_string(&value).unwrap();
    assert!(toml::from_str::<T>(&modified).is_err());
}

fn smoke_case<T>(registry: &EquipmentRegistry, name: &str, cfg: T, env: &EnvironmentState)
where
    T: EquipmentTypedConfig,
{
    let ec = EquipmentConfig::from_typed(name.to_string(), name.to_string(), cfg).unwrap();
    let mut equipment = registry.create(name, ec.clone()).unwrap();
    equipment.init(&ec, env).unwrap();
}

macro_rules! typed_config_tests {
    ($round_trip:ident, $deny_unknown:ident, $toml_round_trip:ident, $toml_deny_unknown:ident, $ty:ty, $sample_fn:ident) => {
        #[test]
        fn $round_trip() {
            assert_round_trip($sample_fn());
        }

        #[test]
        fn $deny_unknown() {
            assert_deny_unknown($sample_fn());
        }

        #[test]
        fn $toml_round_trip() {
            assert_toml_round_trip($sample_fn());
        }

        #[test]
        fn $toml_deny_unknown() {
            assert_toml_deny_unknown($sample_fn());
        }
    };
}

typed_config_tests!(
    round_trip_gas_furnace_config,
    deny_unknown_field_gas_furnace_config,
    toml_round_trip_gas_furnace_config,
    toml_deny_unknown_gas_furnace_config,
    GasFurnaceConfig,
    sample_gas_furnace_config
);
typed_config_tests!(
    round_trip_electric_furnace_config,
    deny_unknown_field_electric_furnace_config,
    toml_round_trip_electric_furnace_config,
    toml_deny_unknown_electric_furnace_config,
    ElectricFurnaceConfig,
    sample_electric_furnace_config
);
typed_config_tests!(
    round_trip_gas_boiler_config,
    deny_unknown_field_gas_boiler_config,
    toml_round_trip_gas_boiler_config,
    toml_deny_unknown_gas_boiler_config,
    GasBoilerConfig,
    sample_gas_boiler_config
);
typed_config_tests!(
    round_trip_electric_boiler_config,
    deny_unknown_field_electric_boiler_config,
    toml_round_trip_electric_boiler_config,
    toml_deny_unknown_electric_boiler_config,
    ElectricBoilerConfig,
    sample_electric_boiler_config
);
typed_config_tests!(
    round_trip_electric_baseboard_config,
    deny_unknown_field_electric_baseboard_config,
    toml_round_trip_electric_baseboard_config,
    toml_deny_unknown_electric_baseboard_config,
    ElectricBaseboardConfig,
    sample_electric_baseboard_config
);
typed_config_tests!(
    round_trip_ideal_hvac_config,
    deny_unknown_field_ideal_hvac_config,
    toml_round_trip_ideal_hvac_config,
    toml_deny_unknown_ideal_hvac_config,
    IdealHvacConfig,
    sample_ideal_hvac_config
);
typed_config_tests!(
    round_trip_central_air_conditioner_config,
    deny_unknown_field_central_air_conditioner_config,
    toml_round_trip_central_air_conditioner_config,
    toml_deny_unknown_central_air_conditioner_config,
    CentralAirConditionerConfig,
    sample_central_ac_config
);
typed_config_tests!(
    round_trip_room_ac_config,
    deny_unknown_field_room_ac_config,
    toml_round_trip_room_ac_config,
    toml_deny_unknown_room_ac_config,
    RoomAcConfig,
    sample_room_ac_config
);

/// The summed supply/return duct UA fields are optional and additive: an
/// explicit pair round-trips through JSON and TOML, an absent pair is omitted
/// from both serialisations, and a legacy payload without the keys still
/// deserialises to `None`.
#[test]
fn duct_ua_fields_round_trip_and_are_omitted_when_absent() {
    let configured = DuctConfig {
        duct_supply_ua_w_k: Some(102.881),
        duct_return_ua_w_k: Some(19.052),
        ..DuctConfig::default()
    };
    let json = serde_json::to_value(&configured).unwrap();
    let back: DuctConfig = serde_json::from_value(json).unwrap();
    assert_eq!(back, configured);
    let toml_text = toml::to_string(&configured).unwrap();
    let back: DuctConfig = toml::from_str(&toml_text).unwrap();
    assert_eq!(back, configured);

    let absent = DuctConfig::default();
    let json = serde_json::to_value(&absent).unwrap();
    assert!(json.get("duct_supply_ua_w_k").is_none());
    assert!(json.get("duct_return_ua_w_k").is_none());
    let toml_text = toml::to_string(&absent).unwrap();
    assert!(!toml_text.contains("duct_supply_ua_w_k"));
    assert!(!toml_text.contains("duct_return_ua_w_k"));

    let legacy: DuctConfig = serde_json::from_value(serde_json::json!({
        "dse_heat": 0.9,
        "duct_zone_id": 2
    }))
    .unwrap();
    assert_eq!(legacy.duct_supply_ua_w_k, None);
    assert_eq!(legacy.duct_return_ua_w_k, None);
}

#[test]
fn duct_ua_fields_validate_as_finite_non_negative_conductance() {
    for (field, value) in [
        ("duct_supply_ua_w_k", -1.0),
        ("duct_return_ua_w_k", -1.0),
        ("duct_supply_ua_w_k", f64::NAN),
        ("duct_return_ua_w_k", f64::NAN),
    ] {
        let mut config = DuctConfig::default();
        if field == "duct_supply_ua_w_k" {
            config.duct_supply_ua_w_k = Some(value);
        } else {
            config.duct_return_ua_w_k = Some(value);
        }
        let err = config
            .validate("test")
            .expect_err("invalid duct conductance must fail validation");
        assert!(err.to_string().contains(field), "{err}");
    }

    DuctConfig {
        duct_supply_ua_w_k: Some(0.0),
        duct_return_ua_w_k: Some(0.0),
        ..DuctConfig::default()
    }
    .validate("test")
    .expect("zero conductance is valid for zero-area ducts");
}

/// The static-fallback site coordinate pair round-trips, is omitted when
/// absent, and rejects a half or out-of-range pair at validation.
#[test]
fn duct_site_coordinates_round_trip_are_omitted_when_absent_and_validate_as_a_pair() {
    let configured = DuctConfig {
        duct_latitude_deg: Some(40.01),
        duct_longitude_deg: Some(-105.27),
        ..DuctConfig::default()
    };
    let json = serde_json::to_value(&configured).unwrap();
    let back: DuctConfig = serde_json::from_value(json).unwrap();
    assert_eq!(back, configured);
    let toml_text = toml::to_string(&configured).unwrap();
    let back: DuctConfig = toml::from_str(&toml_text).unwrap();
    assert_eq!(back, configured);

    let absent = DuctConfig::default();
    let json = serde_json::to_value(&absent).unwrap();
    assert!(json.get("duct_latitude_deg").is_none());
    assert!(json.get("duct_longitude_deg").is_none());
    assert!(absent.validate("test").is_ok());

    for invalid in [
        DuctConfig {
            duct_latitude_deg: Some(40.0),
            ..DuctConfig::default()
        },
        DuctConfig {
            duct_longitude_deg: Some(-105.0),
            ..DuctConfig::default()
        },
        DuctConfig {
            duct_latitude_deg: Some(91.0),
            duct_longitude_deg: Some(-105.0),
            ..DuctConfig::default()
        },
        DuctConfig {
            duct_latitude_deg: Some(40.0),
            duct_longitude_deg: Some(f64::NAN),
            ..DuctConfig::default()
        },
    ] {
        let err = invalid
            .validate("test")
            .expect_err("an invalid coordinate pair must fail validation");
        assert!(err.to_string().contains("duct_latitude_deg"), "{err}");
    }
}

/// An explicit `plf_cd` round-trips, and an absent one is skipped so the
/// serialized form is unchanged for configs that never set it.
#[test]
fn plf_cd_round_trips_and_is_omitted_when_absent() {
    let mut central = sample_central_ac_config();
    central.plf_cd = Some(0.25);
    assert_round_trip(central.clone());
    assert_toml_round_trip(central.clone());
    assert_eq!(central.plf_cd, Some(0.25));

    let absent = sample_central_ac_config();
    let value = serde_json::to_value(&absent).unwrap();
    assert!(
        value.get("plf_cd").is_none(),
        "an absent plf_cd must be omitted from the serialized form"
    );

    let mut room = sample_room_ac_config();
    room.plf_cd = Some(0.25);
    assert_round_trip(room);
}

/// A numeric dehumidifier operating-temperature override round-trips through
/// JSON and TOML, an explicit disable round-trips through JSON, and an omitted
/// limit is skipped so the serialized form is unchanged for configs that never
/// set it.
#[test]
fn dehumidifier_operating_limit_round_trips_and_is_omitted_when_absent() {
    let mut overridden = sample_dehumidifier_config();
    overridden.min_operating_temp_c = Some(Some(5.0));
    overridden.max_operating_temp_c = Some(Some(45.0));
    assert_round_trip(overridden.clone());
    assert_toml_round_trip(overridden);

    let mut disabled = sample_dehumidifier_config();
    disabled.min_operating_temp_c = Some(None);
    disabled.max_operating_temp_c = Some(None);
    assert_round_trip(disabled);

    let omitted = sample_dehumidifier_config();
    let value = serde_json::to_value(&omitted).unwrap();
    assert!(
        value.get("min_operating_temp_c").is_none(),
        "an omitted limit must be skipped in the serialized form"
    );
    assert!(value.get("max_operating_temp_c").is_none());
}

#[test]
fn round_trip_heat_pump_config() {
    assert_round_trip(sample_heat_pump_config());
}

/// The heating capacity retention pair round-trips through JSON and TOML, and
/// an absent pair is skipped so a config that never sets it serializes
/// unchanged.
#[test]
fn heating_capacity_retention_round_trips_and_is_omitted_when_absent() {
    let mut retention = sample_heat_pump_config();
    retention.heating_capacity_retention_fraction = Some(0.425);
    retention.heating_capacity_retention_temp_c = Some(-15.0);
    assert_round_trip(retention.clone());
    assert_toml_round_trip(retention);

    let absent = sample_heat_pump_config();
    let value = serde_json::to_value(&absent).unwrap();
    assert!(
        value.get("heating_capacity_retention_fraction").is_none(),
        "an absent retention fraction must be skipped in the serialized form"
    );
    assert!(value.get("heating_capacity_retention_temp_c").is_none());
}

#[test]
fn heat_pump_config_rejects_unknown_fields() {
    let mut value = serde_json::to_value(sample_heat_pump_config()).unwrap();
    value["unknown_key"] = serde_json::json!(42.0);
    let result: Result<HeatPumpConfig, _> = serde_json::from_value(value);
    let err = result.expect_err("the flattened catcher must reject the key no field consumed");
    assert!(
        err.to_string().contains("unknown_key"),
        "the error must name the unknown key, got: {err}"
    );
}

#[test]
fn toml_round_trip_heat_pump_config() {
    assert_toml_round_trip(sample_heat_pump_config());
}

#[test]
fn toml_heat_pump_config_rejects_unknown_fields() {
    let serialized = toml::to_string(&sample_heat_pump_config()).unwrap();
    let mut value: toml::Value = toml::from_str(&serialized).unwrap();
    if let toml::Value::Table(ref mut table) = value {
        table.insert("unknown_key".to_string(), toml::Value::Integer(42));
    }
    let modified = toml::to_string(&value).unwrap();
    let result: Result<HeatPumpConfig, _> = toml::from_str(&modified);
    let err = result
        .expect_err("the flattened catcher must reject the key no field consumed, in TOML too");
    assert!(
        err.to_string().contains("unknown_key"),
        "the error must name the unknown key, got: {err}"
    );
}

typed_config_tests!(
    round_trip_dehumidifier_config,
    deny_unknown_field_dehumidifier_config,
    toml_round_trip_dehumidifier_config,
    toml_deny_unknown_dehumidifier_config,
    DehumidifierConfig,
    sample_dehumidifier_config
);
typed_config_tests!(
    round_trip_gas_water_heater_config,
    deny_unknown_field_gas_water_heater_config,
    toml_round_trip_gas_water_heater_config,
    toml_deny_unknown_gas_water_heater_config,
    GasWaterHeaterConfig,
    sample_gas_water_heater_config
);
typed_config_tests!(
    round_trip_electric_resistance_water_heater_config,
    deny_unknown_field_electric_resistance_water_heater_config,
    toml_round_trip_electric_resistance_water_heater_config,
    toml_deny_unknown_electric_resistance_water_heater_config,
    ElectricResistanceWaterHeaterConfig,
    sample_electric_resistance_water_heater_config
);
typed_config_tests!(
    round_trip_tankless_water_heater_config,
    deny_unknown_field_tankless_water_heater_config,
    toml_round_trip_tankless_water_heater_config,
    toml_deny_unknown_tankless_water_heater_config,
    TanklessWaterHeaterConfig,
    sample_tankless_water_heater_config
);
typed_config_tests!(
    round_trip_heat_pump_water_heater_config,
    deny_unknown_field_heat_pump_water_heater_config,
    toml_round_trip_heat_pump_water_heater_config,
    toml_deny_unknown_heat_pump_water_heater_config,
    HeatPumpWaterHeaterConfig,
    sample_heat_pump_water_heater_config
);

/// The tankless fixture target is an additive optional config field: an
/// explicit value round-trips, while an unset value preserves the old
/// serialized shape and deserializes as absent.
#[test]
fn tankless_fixture_delivery_temp_c_round_trips_and_is_omitted_when_unset() {
    let configured = TanklessWaterHeaterConfig {
        fixture_delivery_temp_c: Some(43.5),
        ..sample_tankless_water_heater_config()
    };
    assert_round_trip(configured.clone());
    assert_toml_round_trip(configured);

    let unset = sample_tankless_water_heater_config();
    let json = serde_json::to_value(&unset).unwrap();
    assert!(json.get("fixture_delivery_temp_c").is_none());
    let toml_text = toml::to_string(&unset).unwrap();
    assert!(!toml_text.contains("fixture_delivery_temp_c"));

    let legacy: TanklessWaterHeaterConfig = serde_json::from_value(serde_json::json!({
        "fuel_type": "Gas"
    }))
    .unwrap();
    assert_eq!(legacy.fixture_delivery_temp_c, None);
}

typed_config_tests!(
    round_trip_battery_config,
    deny_unknown_field_battery_config,
    toml_round_trip_battery_config,
    toml_deny_unknown_battery_config,
    BatteryConfig,
    sample_battery_config
);
typed_config_tests!(
    round_trip_ev_config,
    deny_unknown_field_ev_config,
    toml_round_trip_ev_config,
    toml_deny_unknown_ev_config,
    EvConfig,
    sample_ev_config
);

/// `driver_mode` is an optional, backward-compatible field: omitted (the
/// default) it is absent from both serialisations and resolves to `Auto`;
/// explicit `Auto` and `Manual` round-trip through JSON and TOML; an invalid
/// string is rejected by both.
#[test]
fn ev_driver_mode_is_omitted_when_unset_and_round_trips_when_set() {
    let omitted = sample_ev_config();
    assert_eq!(omitted.driver_mode, None);
    let json = serde_json::to_value(&omitted).unwrap();
    assert!(
        json.get("driver_mode").is_none(),
        "an unset driver_mode must be absent from the JSON serialisation"
    );
    let toml_text = toml::to_string(&omitted).unwrap();
    assert!(
        !toml_text.contains("driver_mode"),
        "an unset driver_mode must be absent from the TOML serialisation, got:\n{toml_text}"
    );
    let from_json: EvConfig = serde_json::from_value(json).unwrap();
    assert_eq!(from_json.driver_mode, None);
    let from_toml: EvConfig = toml::from_str(&toml_text).unwrap();
    assert_eq!(from_toml.driver_mode, None);

    for mode in [EvDriverMode::Auto, EvDriverMode::Manual] {
        let cfg = EvConfig {
            driver_mode: Some(mode),
            ..sample_ev_config()
        };
        let value = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            value.get("driver_mode"),
            Some(&serde_json::json!(mode.to_string())),
            "an explicit driver_mode serialises under its own key"
        );
        let back: EvConfig = serde_json::from_value(value).unwrap();
        assert_eq!(back.driver_mode, Some(mode));

        let toml_text = toml::to_string(&cfg).unwrap();
        let back: EvConfig = toml::from_str(&toml_text).unwrap();
        assert_eq!(back.driver_mode, Some(mode));
    }

    for bad in ["Automatic", "On", "", "auto_"] {
        let mut value = serde_json::to_value(sample_ev_config()).unwrap();
        value["driver_mode"] = serde_json::json!(bad);
        assert!(
            serde_json::from_value::<EvConfig>(value).is_err(),
            "JSON must reject driver_mode '{bad}'"
        );

        let mut table: toml::Value =
            toml::from_str(&toml::to_string(&sample_ev_config()).unwrap()).unwrap();
        if let toml::Value::Table(ref mut table) = table {
            table.insert(
                "driver_mode".to_string(),
                toml::Value::String(bad.to_string()),
            );
        }
        assert!(
            toml::from_str::<EvConfig>(&toml::to_string(&table).unwrap()).is_err(),
            "TOML must reject driver_mode '{bad}'"
        );
    }
}

typed_config_tests!(
    round_trip_pv_config,
    deny_unknown_field_pv_config,
    toml_round_trip_pv_config,
    toml_deny_unknown_pv_config,
    PvConfig,
    sample_pv_config
);

#[test]
fn pv_mount_location_toml_defaults_and_rejects_unknown_values() {
    let pv: PvConfig = toml::from_str("capacity_w = 5000.0").expect("PV TOML parses");
    assert_eq!(pv.mount_location, PvMountLocation::Roof);
    let dc: DcPvConfig = toml::from_str("capacity_w = 5000.0").expect("DC PV TOML parses");
    assert_eq!(dc.mount_location, PvMountLocation::Roof);

    let invalid = "capacity_w = 5000.0\nmount_location = \"wall\"";
    assert!(toml::from_str::<PvConfig>(invalid).is_err());
    assert!(toml::from_str::<DcPvConfig>(invalid).is_err());
}

#[test]
fn active_pv_models_round_trip_through_toml() {
    let mut config = sample_pv_config();
    config.inverter_efficiency = None;
    config.inverter_capacity_w = Some(5000.0);
    config.export_limit_w = Some(4000.0);
    config.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    config.inverter_model = Some(PvInverterModelConfig::Sandia {
        p_dc0_w: 5200.0,
        p_s0_w: 100.0,
        c0_per_w: -2e-6,
    });
    config.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 0.9,
    });
    config.validate().unwrap();
    assert_toml_round_trip(config);
}

typed_config_tests!(
    round_trip_generator_config,
    deny_unknown_field_generator_config,
    toml_round_trip_generator_config,
    toml_deny_unknown_generator_config,
    GeneratorConfig,
    sample_generator_config
);
typed_config_tests!(
    round_trip_ventilation_config,
    deny_unknown_field_ventilation_config,
    toml_round_trip_ventilation_config,
    toml_deny_unknown_ventilation_config,
    VentilationConfig,
    sample_ventilation_config
);

#[test]
fn all_equipment_types_init_without_error() {
    let registry = EquipmentRegistry::new();
    let env = sample_env();

    smoke_case(&registry, "Gas Furnace", sample_gas_furnace_config(), &env);
    smoke_case(
        &registry,
        "Electric Furnace",
        sample_electric_furnace_config(),
        &env,
    );
    smoke_case(&registry, "Gas Boiler", sample_gas_boiler_config(), &env);
    smoke_case(
        &registry,
        "Electric Boiler",
        sample_electric_boiler_config(),
        &env,
    );
    smoke_case(
        &registry,
        "Electric Baseboard",
        sample_electric_baseboard_config(),
        &env,
    );
    smoke_case(&registry, "Ideal HVAC", sample_ideal_hvac_config(), &env);
    smoke_case(
        &registry,
        "Air Conditioner",
        sample_central_ac_config(),
        &env,
    );
    smoke_case(&registry, "Room AC", sample_room_ac_config(), &env);
    smoke_case(&registry, "ASHP Heater", sample_heat_pump_config(), &env);
    smoke_case(
        &registry,
        "Dehumidifier",
        sample_dehumidifier_config(),
        &env,
    );
    smoke_case(
        &registry,
        "Gas Water Heater",
        sample_gas_water_heater_config(),
        &env,
    );
    smoke_case(
        &registry,
        "Electric Resistance Water Heater",
        sample_electric_resistance_water_heater_config(),
        &env,
    );
    smoke_case(
        &registry,
        "Gas Tankless Water Heater",
        sample_tankless_water_heater_config(),
        &env,
    );
    smoke_case(
        &registry,
        "Heat Pump Water Heater",
        sample_heat_pump_water_heater_config(),
        &env,
    );
    smoke_case(&registry, "Battery", sample_battery_config(), &env);
    smoke_case(&registry, "EV", sample_ev_config(), &env);
    smoke_case(&registry, "PV", sample_pv_config(), &env);
    smoke_case(&registry, "Gas Generator", sample_generator_config(), &env);
    smoke_case(&registry, "HRV", sample_ventilation_config(), &env);
}

// ---------------------------------------------------------------------------
// Canonical multi-zone manifest schema
// ---------------------------------------------------------------------------

fn manifest_base() -> String {
    r#"
schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 60.0
volume_m3 = 150.0

[[zones]]
key = "study"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
"#
    .to_string()
}

#[test]
fn zone_manifest_parses_toml_and_json_and_apportions_occupancy_by_floor_area() {
    use hares_input::{ZoneManifest, parse_zone_manifest_str};

    let toml = format!(
        "{}{}",
        manifest_base(),
        r#"
[[partitions]]
id = "partition-living-study"
zone_a = "living"
zone_b = "study"
area_m2 = 12.0
r_value_m2_k_w = 0.5
azimuth_deg = 90.0

[[doorways]]
connection_id = "living-study-door"
zone_a = "living"
zone_b = "study"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[hvac_bindings]]
equipment = "Heat1"
zone_key = "living"
heating_setpoint_c = 21.0

[[zone_loads]]
load = "Plug Loads"
zone_key = "study"
"#
    );
    let manifest: ZoneManifest =
        parse_zone_manifest_str(&toml, "test manifest").expect("the manifest parses");
    assert_eq!(manifest.schema_version, 1);
    assert!(manifest.apportion_by_floor_area);
    assert_eq!(manifest.zones.len(), 2);
    assert_eq!(manifest.partitions.len(), 1);
    assert_eq!(manifest.doorways[0].discharge_coeff, 0.60);
    assert_eq!(manifest.hvac_bindings[0].equipment, "Heat1");
    assert_eq!(manifest.zone_loads[0].load, "Plug Loads");
    let occupancy = manifest.resolved_occupancy().expect("occupancy apportions");
    assert_eq!(occupancy.len(), 2);
    let sum: f64 = occupancy.iter().map(|row| row.share).sum();
    assert!((sum - 1.0).abs() <= 1e-12, "shares sum to one: {sum}");
    assert!((occupancy[0].share - 0.6).abs() < 1e-12);
    assert!((occupancy[1].share - 0.4).abs() < 1e-12);

    let json = r#"{
        "schema_version": 1,
        "zones": [
            {"key": "living", "conditioning": "conditioned", "floor_area_m2": 60.0, "volume_m3": 150.0},
            {"key": "study", "conditioning": "unconditioned", "floor_area_m2": 40.0, "volume_m3": 100.0}
        ],
        "occupancy": [
            {"zone_key": "living", "schedule_column": "occupants", "share": 0.75},
            {"zone_key": "study", "share": 0.25}
        ]
    }"#;
    let manifest: ZoneManifest =
        parse_zone_manifest_str(json, "test manifest json").expect("JSON manifest parses");
    assert_eq!(manifest.occupancy.len(), 2);
    assert_eq!(
        manifest.occupancy[0].schedule_column.as_deref(),
        Some("occupants")
    );
}

#[test]
fn zone_manifest_area_validation_excludes_non_indoor_zone_areas() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut building = hares_input::parse_hpxml(
        &root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the HPXML fixture parses");
    let manifest = hares_input::parse_zone_manifest_str(
        &format!(
            r#"
schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_LIVING_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_LIVING_VOLUME_M3}

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_BEDROOM_VOLUME_M3}

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_SUNROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_SUNROOM_VOLUME_M3}

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "unconditioned"
floor_area_m2 = 50.0
volume_m3 = 130.0
"#
        ),
        "manifest with an additional attic",
    )
    .expect("the manifest parses");

    hares_input::apply_zone_manifest(&mut building, &manifest)
        .expect("non-indoor floor area must not enter the indoor-area comparison");
    assert!(
        building
            .zone_by_key(&hares_types::ZoneKey::from("storage_attic"))
            .is_some()
    );
}

#[test]
fn zone_manifest_area_validation_rejects_indoor_growth_and_total_area_loss() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml");
    for (living_area, attic_area, expected) in [(120.0, 0.01, "exceeds"), (100.0, 5.0, "below")] {
        let mut building = hares_input::parse_hpxml(&source).expect("the HPXML fixture parses");
        let manifest = hares_input::parse_zone_manifest_str(
            &format!(
                r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {living_area}
volume_m3 = 270.0

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "unconditioned"
floor_area_m2 = {attic_area}
volume_m3 = 13.0
"#
            ),
            "manifest with invalid area accounting",
        )
        .expect("the manifest parses");
        let err = hares_input::apply_zone_manifest(&mut building, &manifest)
            .expect_err("indoor growth or net area loss must fail closed");
        assert!(
            err.to_string().contains(expected) && err.to_string().contains("1 percent"),
            "the area error identifies the violated bound: {err}"
        );
    }
}

#[test]
fn zone_manifest_rejects_indoor_only_fields_on_non_indoor_zones() {
    use hares_input::parse_zone_manifest_str;

    let manifest = |kind: &str, snippet: &str| {
        format!(
            r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 60.0
volume_m3 = 150.0

[[zones]]
key = "auxiliary"
kind = "{kind}"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
{snippet}
"#
        )
    };
    for (kind, snippet, field) in [
        (
            "attic",
            "residual_partition_mass_area_m2 = 4.0",
            "residual_partition_mass_area_m2",
        ),
        ("garage", "infiltration_weight = 0.5", "infiltration_weight"),
        (
            "foundation",
            "ventilation_flow_m3_s = 0.02",
            "ventilation_flow_m3_s",
        ),
        (
            "attic",
            "ventilation_schedule_column = \"fan\"",
            "ventilation_schedule_column",
        ),
    ] {
        let err = parse_zone_manifest_str(&manifest(kind, snippet), "manifest")
            .expect_err(&format!("{field} on {kind} must fail closed"));
        let message = err.to_string();
        assert!(
            message.contains(field)
                && message.contains("indoor zones")
                && message.contains("auxiliary"),
            "the error names the zone and rejected field: {message}"
        );
    }
    for kind in ["attic", "garage", "foundation"] {
        for (snippet, field) in [
            ("heating_setpoint_c = 21.0", "heating_setpoint_c"),
            ("cooling_setpoint_c = 25.0", "cooling_setpoint_c"),
            ("[zones.setpoints]\nheating_c = 21.0", "setpoints"),
        ] {
            let err = parse_zone_manifest_str(&manifest(kind, snippet), "manifest")
                .expect_err(&format!("{field} on {kind} must fail closed"));
            let message = err.to_string();
            assert!(
                message.contains(field)
                    && message.contains("conditioned indoor zones")
                    && message.contains(&format!("a {kind} zone"))
                    && message.contains("auxiliary"),
                "the error names the zone, kind, and conditioned-indoor rule: {message}"
            );
        }
    }
}

#[test]
fn zone_manifest_rejects_setpoints_on_unconditioned_indoor_zones() {
    use hares_input::parse_zone_manifest_str;

    let manifest = |snippet: &str| {
        format!(
            r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 60.0
volume_m3 = 150.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
{snippet}
"#
        )
    };
    for (snippet, field) in [
        ("heating_setpoint_c = 21.0", "heating_setpoint_c"),
        ("cooling_setpoint_c = 25.0", "cooling_setpoint_c"),
        ("[zones.setpoints]\nheating_c = 21.0", "setpoints"),
        ("[zones.setpoints]", "setpoints"),
    ] {
        let err = parse_zone_manifest_str(&manifest(snippet), "manifest").expect_err(&format!(
            "{field} on an unconditioned indoor zone must fail closed"
        ));
        let message = err.to_string();
        assert!(
            message.contains(field)
                && message.contains("conditioned indoor zones")
                && message.contains("an unconditioned indoor zone")
                && message.contains("sunroom"),
            "the error names the zone, field, and unconditioned rule: {message}"
        );
    }
}

#[test]
fn zone_manifest_rejects_non_empty_manifest_without_an_indoor_zone() {
    use hares_input::parse_zone_manifest_str;

    let text = r#"schema_version = 1

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
"#;
    let err = parse_zone_manifest_str(text, "manifest")
        .expect_err("a non-empty attic-only manifest must fail closed");
    assert!(
        err.to_string()
            .contains("must declare at least one indoor zone"),
        "the error names the missing indoor zone: {err}"
    );

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut building = hares_input::parse_hpxml(
        &root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the HPXML fixture parses");
    let before = building.clone();
    let mut manifest = parse_zone_manifest_str(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 60.0
volume_m3 = 150.0

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
"#,
        "manifest",
    )
    .expect("the mixed manifest parses");
    manifest
        .zones
        .retain(|zone| zone.kind != hares_types::SpaceKind::Indoor);
    let err = hares_input::apply_zone_manifest(&mut building, &manifest)
        .expect_err("a non-empty manifest with no indoor zone must fail closed at apply");
    assert!(
        err.to_string()
            .contains("must declare at least one indoor zone"),
        "the error names the missing indoor zone: {err}"
    );
    assert_eq!(
        building, before,
        "a rejected no-indoor manifest must leave the building untouched"
    );

    let empty = parse_zone_manifest_str("schema_version = 1", "empty manifest")
        .expect("an empty manifest remains valid");
    hares_input::apply_zone_manifest(&mut building, &empty)
        .expect("an empty manifest is a no-op rather than a missing-indoor error");
    assert_eq!(
        building, before,
        "an empty manifest leaves the building exactly unchanged"
    );
}

#[test]
fn apply_zone_manifest_rejects_duplicate_partition_ids_and_stages_atomically() {
    use hares_input::parse_zone_manifest_str;

    let duplicate = format!(
        "{}\n[[partitions]]\nid = \"shared\"\nzone_a = \"living\"\nzone_b = \"study\"\narea_m2 = 5.0\nr_value_m2_k_w = 0.5\n[[partitions]]\nid = \"shared\"\nzone_a = \"living\"\nzone_b = \"study\"\narea_m2 = 5.0\nr_value_m2_k_w = 0.5\n",
        manifest_base()
    );
    let err = parse_zone_manifest_str(&duplicate, "manifest")
        .expect_err("duplicate explicit partition ids must fail validation");
    assert!(
        err.to_string()
            .contains("zone manifest declares duplicate partition id 'shared'"),
        "the error names the duplicate partition id: {err}"
    );

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml");
    let three_zone_manifest = |partitions: &str, doorways: &str| {
        format!(
            r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_LIVING_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_LIVING_VOLUME_M3}

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_BEDROOM_VOLUME_M3}

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_SUNROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_SUNROOM_VOLUME_M3}
{partitions}
{doorways}
"#
        )
    };

    let mut building = hares_input::parse_hpxml(&source).expect("the HPXML fixture parses");
    let existing_boundary = building
        .boundaries
        .first()
        .expect("the fixture has a boundary")
        .id
        .clone();
    let before = building.clone();
    let collision_manifest = parse_zone_manifest_str(
        &three_zone_manifest(
            &format!(
                "[[partitions]]\nid = \"{existing_boundary}\"\nzone_a = \"living\"\nzone_b = \"bedroom\"\narea_m2 = 10.0\nr_value_m2_k_w = 0.5\n"
            ),
            "",
        ),
        "manifest",
    )
    .expect("the collision manifest parses");
    let err = hares_input::apply_zone_manifest(&mut building, &collision_manifest)
        .expect_err("a partition id colliding with an existing boundary must fail closed");
    assert!(
        err.to_string()
            .contains("duplicates an existing boundary id"),
        "the error names the boundary id collision: {err}"
    );
    assert_eq!(
        building, before,
        "a rejected boundary-id collision must leave the building untouched"
    );

    let missing_door_manifest = parse_zone_manifest_str(
        &three_zone_manifest(
            "",
            "[[doorways]]\nconnection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"sunroom\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 1.0\ndoor_id = \"MissingDoor\"\n",
        ),
        "manifest",
    )
    .expect("the missing-door manifest parses");
    let err = hares_input::apply_zone_manifest(&mut building, &missing_door_manifest)
        .expect_err("a doorway naming no boundary must fail closed");
    assert!(
        err.to_string().contains("matches no boundary"),
        "the error names the missing doorway door: {err}"
    );
    assert_eq!(
        building, before,
        "a rejected missing doorway must leave the building untouched"
    );

    let overdraw_manifest = parse_zone_manifest_str(
        &three_zone_manifest(
            "[[partitions]]\nid = \"huge\"\nzone_a = \"living\"\nzone_b = \"bedroom\"\narea_m2 = 100.0\nr_value_m2_k_w = 0.5\n",
            "",
        ),
        "manifest",
    )
    .expect("the overdraw manifest parses");
    let err = hares_input::apply_zone_manifest(&mut building, &overdraw_manifest)
        .expect_err("a late partition wall-mass overdraw must fail closed");
    assert!(
        err.to_string().contains("overdraw"),
        "the error names the partition wall-mass overdraw: {err}"
    );
    assert_eq!(
        building, before,
        "a rejected late partition wall-mass overdraw must leave the building untouched"
    );
}

#[test]
fn apply_zone_manifest_rejects_partition_ids_colliding_with_generated_mass_and_furniture() {
    use hares_input::parse_zone_manifest_str;

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml");
    let mut building = hares_input::parse_hpxml(&source).expect("the HPXML fixture parses");
    let before = building.clone();

    for generated_id in ["living_interior_wall", "living_furniture"] {
        let manifest_toml = format!(
            r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_LIVING_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_LIVING_VOLUME_M3}

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_BEDROOM_VOLUME_M3}

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_SUNROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_SUNROOM_VOLUME_M3}

[[partitions]]
id = "{generated_id}"
zone_a = "living"
zone_b = "bedroom"
area_m2 = 5.0
r_value_m2_k_w = 0.5
"#
        );
        let manifest = parse_zone_manifest_str(&manifest_toml, "manifest")
            .expect("the generated-id collision manifest parses");
        let Err(err) = hares_input::apply_zone_manifest(&mut building, &manifest) else {
            panic!(
                "partition id '{generated_id}' colliding with a regenerated boundary must fail closed"
            );
        };
        assert!(
            err.to_string().contains(generated_id),
            "the error names the colliding generated boundary id '{generated_id}': {err}"
        );
        assert_eq!(
            building, before,
            "a rejected generated-boundary collision must leave the building untouched"
        );
    }
}

#[test]
fn apply_zone_manifest_rejects_unconditioned_only_manifest_unchanged() {
    use hares_input::parse_zone_manifest_str;

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut building = hares_input::parse_hpxml(
        &root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the HPXML fixture parses");
    let before = building.clone();
    let manifest = parse_zone_manifest_str(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.841727
"#,
        "unconditioned-only manifest",
    )
    .expect("an unconditioned indoor manifest passes boundary validation");
    let err = hares_input::apply_zone_manifest(&mut building, &manifest)
        .expect_err("a manifest with no conditioned indoor zone must fail apply");
    assert!(
        err.to_string()
            .contains("must declare at least one conditioned indoor zone"),
        "the error names the missing conditioned indoor zone: {err}"
    );
    assert_eq!(
        building, before,
        "a rejected unconditioned-only manifest must leave the building untouched"
    );
}

#[test]
fn zone_manifest_rejects_conditioned_non_indoor_zones() {
    use hares_input::parse_zone_manifest_str;

    for kind in ["attic", "garage", "foundation"] {
        let manifest = format!(
            r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 60.0
volume_m3 = 150.0

[[zones]]
key = "aux_{kind}"
kind = "{kind}"
conditioning = "conditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
"#
        );
        let err = parse_zone_manifest_str(&manifest, "manifest").expect_err(&format!(
            "conditioned {kind} manifest zone must fail closed"
        ));
        let message = err.to_string();
        assert!(
            message.contains(&format!("aux_{kind}"))
                && message.contains(kind)
                && message.contains("indoor zones"),
            "the error must name the zone key, kind, and indoor-only rule: {message}"
        );
    }
}

#[test]
fn zone_manifest_rejects_unknown_fields_and_unsupported_versions() {
    use hares_input::parse_zone_manifest_str;

    let unknown_top = format!("{}\nunknown_key = 1\n", manifest_base());
    let err = parse_zone_manifest_str(&unknown_top, "manifest")
        .expect_err("unknown top-level field must fail");
    assert!(err.to_string().contains("unknown"));

    let unknown_zone = manifest_base().replace(
        "floor_area_m2 = 60.0",
        "floor_area_m2 = 60.0\nunknown_zone_field = 2",
    );
    let err = parse_zone_manifest_str(&unknown_zone, "manifest")
        .expect_err("unknown nested field must fail");
    assert!(err.to_string().contains("unknown"));

    let wrong_version = manifest_base().replace("schema_version = 1", "schema_version = 2");
    let err = parse_zone_manifest_str(&wrong_version, "manifest")
        .expect_err("unsupported schema_version must fail");
    assert!(err.to_string().contains("schema_version"));
}

#[test]
fn zone_manifest_rejects_malformed_doorways_partitions_occupancy_and_weights() {
    use hares_input::parse_zone_manifest_str;

    let with_doorway = |body: &str| format!("{}\n[[doorways]]\n{body}\n", manifest_base());
    let cases: Vec<(String, &str)> = vec![
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"living\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 1.0",
            ),
            "itself",
        ),
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"missing\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 1.0",
            ),
            "unknown zone",
        ),
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.0\nheight_m = 2.1\nopen_fraction = 1.0",
            ),
            "width_m",
        ),
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 1.5",
            ),
            "open_fraction",
        ),
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.9\nheight_m = 2.1\ndischarge_coeff = 1.5\nopen_fraction = 1.0",
            ),
            "discharge_coeff",
        ),
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 0.5\nschedule_column = \"door_open\"",
            ),
            "not both",
        ),
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.9\nheight_m = 2.1\nschedule_column = \"door_open\"\ndoor_id = \"Door1\"",
            ),
            "conductive door",
        ),
        (
            with_doorway(
                "connection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 1.0\nsizing_open_fraction = 1.5",
            ),
            "sizing_open_fraction",
        ),
        (
            format!(
                "{}\n[[doorways]]\nconnection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 1.0\n[[doorways]]\nconnection_id = \"d\"\nzone_a = \"living\"\nzone_b = \"study\"\nwidth_m = 0.9\nheight_m = 2.1\nopen_fraction = 1.0\n",
                manifest_base()
            ),
            "duplicate doorway",
        ),
        (
            format!(
                "{}\n[[partitions]]\nzone_a = \"living\"\nzone_b = \"study\"\narea_m2 = 0.0\nr_value_m2_k_w = 0.5\n",
                manifest_base()
            ),
            "area_m2",
        ),
        (
            format!(
                "{}\n[[partitions]]\nzone_a = \"living\"\nzone_b = \"study\"\narea_m2 = 10.0\n",
                manifest_base()
            ),
            "r_value_m2_k_w or material_layers",
        ),
        (
            format!(
                "{}\n[[partitions]]\nzone_a = \"living\"\nzone_b = \"study\"\narea_m2 = 10.0\nr_value_m2_k_w = 0.5\n[[partitions.material_layers]]\nthickness_m = 0.1\nconductivity_w_m_k = 0.5\n",
                manifest_base()
            ),
            "exactly one",
        ),
        (
            format!(
                "{}\n[[partitions]]\nzone_a = \"living\"\nzone_b = \"study\"\narea_m2 = 10.0\nconstruction = \"Interior Wall\"\nr_value_m2_k_w = 0.5\n",
                manifest_base()
            ),
            "exactly one",
        ),
        (
            format!(
                "{}\n[[occupancy]]\nzone_key = \"living\"\nshare = 0.7\n[[occupancy]]\nzone_key = \"study\"\nshare = 0.7\n",
                manifest_base()
            ),
            "sum to 1.0",
        ),
        (
            manifest_base()
                .replace(
                    "volume_m3 = 150.0",
                    "volume_m3 = 150.0\ninfiltration_weight = 0.6",
                )
                .replace(
                    "volume_m3 = 100.0",
                    "volume_m3 = 100.0\ninfiltration_weight = 0.6",
                ),
            "sum to 1.0",
        ),
        (
            manifest_base().replace(
                "volume_m3 = 150.0",
                "volume_m3 = 150.0\ninfiltration_weight = 0.4",
            ),
            "for every indoor zone",
        ),
        (
            format!(
                "{}\n[[zone_loads]]\nload = \"Plug Loads\"\nzone_key = \"living\"\n[[zone_loads]]\nload = \"Plug Loads\"\nzone_key = \"study\"\n",
                manifest_base()
            ),
            "duplicate zone_loads",
        ),
    ];
    for (manifest, needle) in cases {
        let err = parse_zone_manifest_str(&manifest, "manifest")
            .expect_err(&format!("manifest must fail with '{needle}'"));
        assert!(
            err.to_string().contains(needle),
            "expected '{needle}' in manifest error: {err}"
        );
    }
}

#[test]
fn one_zone_manifest_geometry_overrides_keep_volume_and_height_consistent() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml");
    let build = |manifest_body: &str| {
        let mut building = hares_input::parse_hpxml(&source).expect("the HPXML fixture parses");
        let original_area = building
            .zones
            .iter()
            .find(|zone| zone.kind == hares_types::SpaceKind::Indoor)
            .and_then(|zone| zone.floor_area_m2)
            .expect("the fixture has an indoor floor area");
        let original_height = building
            .zones
            .iter()
            .find(|zone| zone.kind == hares_types::SpaceKind::Indoor)
            .and_then(|zone| zone.height_m)
            .expect("the fixture has an indoor height");
        let original_volume = building
            .zones
            .iter()
            .find(|zone| zone.kind == hares_types::SpaceKind::Indoor)
            .and_then(|zone| zone.volume_m3)
            .expect("the fixture has an indoor volume");
        let manifest = hares_input::parse_zone_manifest_str(manifest_body, "geometry manifest")
            .expect("the manifest parses");
        hares_input::apply_zone_manifest(&mut building, &manifest).expect("the manifest applies");
        let zone = building
            .zone_by_key(&hares_types::ZoneKey::from("living"))
            .expect("the manifest zone is present");
        (
            zone.floor_area_m2.expect("area"),
            zone.height_m.expect("height"),
            zone.volume_m3.expect("volume"),
            building.conditioned_volume_m3,
            building.ceiling_height_m,
            original_area,
            original_height,
            original_volume,
        )
    };

    // Explicit height derives volume from the declared height, not the
    // inherited volume, and reconciles building conditioned totals.
    let (area, height, volume, bldg_volume, bldg_height, _, _, inherited_volume) = build(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
height_m = 3.0
"#,
    );
    assert_eq!(height, 3.0);
    assert!((volume - area * 3.0).abs() < 1e-9);
    assert_ne!(volume, inherited_volume);
    assert!((bldg_volume - area * 3.0).abs() < 1e-9);
    assert!((bldg_height - 3.0).abs() < 1e-9);

    // Explicit volume derives height from the declared volume, not the
    // inherited height, and reconciles building conditioned totals.
    let (area, height, volume, bldg_volume, bldg_height, _, inherited_height, _) = build(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 333.0
"#,
    );
    assert_eq!(volume, 333.0);
    assert!((height - 333.0 / area).abs() < 1e-9);
    assert_ne!(height, inherited_height);
    assert!((bldg_volume - 333.0).abs() < 1e-9);
    assert!((bldg_height - 333.0 / area).abs() < 1e-9);

    // A changed floor area scales the inherited height into a consistent
    // volume instead of keeping the old volume, and updates building totals.
    let changed_area = 111.483648 * 1.005;
    let (area, height, volume, bldg_volume, bldg_height, _, inherited_height, inherited_volume) =
        build(&format!(
            r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = {changed_area}
"#
        ));
    assert_eq!(area, changed_area);
    assert_eq!(height, inherited_height);
    assert!((volume - changed_area * inherited_height).abs() < 1e-9);
    assert_ne!(volume, inherited_volume);
    assert!((bldg_volume - changed_area * inherited_height).abs() < 1e-9);
    assert!((bldg_height - inherited_height).abs() < 1e-9);

    // With no geometry override the inherited values are preserved exactly.
    let (
        area,
        height,
        volume,
        bldg_volume,
        bldg_height,
        original_area,
        original_height,
        original_volume,
    ) = build(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
"#,
    );
    assert_eq!(area, original_area);
    assert_eq!(height, original_height);
    assert_eq!(volume, original_volume);
    assert!((bldg_volume - original_volume).abs() < 1e-9);
    assert!((bldg_height - original_height).abs() < 1e-9);
}

#[test]
fn zone_manifest_rejects_inconsistent_area_height_volume_triple() {
    let manifest = r#"
schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 100.0
height_m = 2.5
volume_m3 = 500.0
"#;
    let result = hares_input::parse_zone_manifest_str(manifest, "manifest");
    assert!(
        result.is_err(),
        "inconsistent floor_area/height/volume triple must fail validation: {result:?}"
    );
}

#[test]
fn zone_manifest_rejects_implausible_setpoints_at_every_surface() {
    let manifest = |extra_zone: &str, binding: &str| {
        format!(
            r#"
schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 100.0
volume_m3 = 250.0
{extra_zone}

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"
{binding}
"#
        )
    };
    for (surface, text) in [
        ("flat", manifest("heating_setpoint_c = 70.0", "")),
        (
            "nested",
            manifest("[zones.setpoints]\nheating_c = 70.0", ""),
        ),
        ("binding", manifest("", "cooling_setpoint_c = -40.0")),
    ] {
        let err = hares_input::parse_zone_manifest_str(&text, surface)
            .expect_err("an implausible Fahrenheit-scale setpoint must fail closed");
        assert!(
            err.to_string().contains("plausible setpoint band"),
            "{surface}: error must name the plausibility failure: {err}"
        );
    }
    let disabled = manifest(
        &format!(
            "heating_setpoint_c = {}\ncooling_setpoint_c = {}",
            hares_physics::constants::HEATING_DISABLED_SETPOINT_C,
            hares_physics::constants::COOLING_DISABLED_SETPOINT_C
        ),
        "",
    );
    hares_input::parse_zone_manifest_str(&disabled, "disabled")
        .expect("per-axis disabled sentinels are admitted");
}

#[test]
fn zone_manifest_rejects_blank_display_name() {
    let manifest = r#"
schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
display_name = "   "
floor_area_m2 = 100.0
volume_m3 = 250.0
"#;
    let err = hares_input::parse_zone_manifest_str(manifest, "blank-display")
        .expect_err("a whitespace-only display_name must fail validation");
    assert!(
        err.to_string().contains("display_name"),
        "the error must name the blank display name: {err}"
    );
}

#[test]
fn apply_zone_manifest_revalidates_inherited_geometry_triple() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut building = hares_input::parse_hpxml(
        &root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the HPXML fixture parses");
    let before = building.clone();
    let manifest = hares_input::parse_zone_manifest_str(
        r#"schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
height_m = 2.0
volume_m3 = 999.0
"#,
        "inherited geometry manifest",
    )
    .expect("the manifest parses");
    let err = hares_input::apply_zone_manifest(&mut building, &manifest)
        .expect_err("an inherited floor area with inconsistent height and volume must fail closed");
    assert!(
        err.to_string().contains("inconsistent"),
        "the error names the inconsistent resolved triple: {err}"
    );
    assert_eq!(
        building, before,
        "a rejected overlay must leave the building untouched"
    );
}

#[test]
fn apply_zone_manifest_remaps_manual_j_inputs_for_identity_and_single_zone_rename() {
    use hares_input::hpxml::building::ManualJDesignInputs;
    use hares_types::{Conditioning, SpaceKind, ZoneKey};

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml");
    let with_manual_j = || {
        let mut building = hares_input::parse_hpxml(&source).expect("the HPXML fixture parses");
        let old_key = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Indoor)
            .expect("one indoor zone")
            .key
            .clone();
        building.space_manual_j_inputs = vec![(
            old_key.clone(),
            ManualJDesignInputs {
                sensible_w: Some(500.0),
                latent_w: Some(100.0),
                occupants: Some(2.0),
            },
        )];
        (building, old_key)
    };

    let (mut identity_building, old_key) = with_manual_j();
    let identity_manifest = hares_input::parse_zone_manifest_str(
        &format!(
            r#"schema_version = 1

[[zones]]
key = "{}"
conditioning = "conditioned"
"#,
            old_key.0
        ),
        "identity manifest",
    )
    .expect("the identity manifest parses");
    hares_input::apply_zone_manifest(&mut identity_building, &identity_manifest)
        .expect("identity-preserving overlay keeps the Manual J record");
    assert_eq!(identity_building.space_manual_j_inputs.len(), 1);
    assert_eq!(identity_building.space_manual_j_inputs[0].0, old_key);
    assert_eq!(
        identity_building.space_manual_j_inputs[0].1.sensible_w,
        Some(500.0)
    );

    let (mut renamed_building, _) = with_manual_j();
    let renamed_manifest = hares_input::parse_zone_manifest_str(
        r#"schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
"#,
        "rename manifest",
    )
    .expect("the rename manifest parses");
    hares_input::apply_zone_manifest(&mut renamed_building, &renamed_manifest)
        .expect("an unambiguous single-zone rename remaps the Manual J record");
    assert_eq!(renamed_building.space_manual_j_inputs.len(), 1);
    assert_eq!(
        renamed_building.space_manual_j_inputs[0].0,
        ZoneKey::from("living")
    );
    assert!(
        renamed_building
            .zones
            .iter()
            .any(|zone| zone.kind == SpaceKind::Indoor
                && zone.key == ZoneKey::from("living")
                && zone.conditioning == Conditioning::Conditioned)
    );
}

#[test]
fn apply_zone_manifest_rejects_incompatible_manual_j_overlay_unchanged() {
    use hares_input::hpxml::building::ManualJDesignInputs;
    use hares_types::SpaceKind;

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut building = hares_input::parse_hpxml(
        &root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the HPXML fixture parses");
    let indoor = building
        .zones
        .iter()
        .find(|zone| zone.kind == SpaceKind::Indoor)
        .expect("one indoor zone")
        .clone();
    building.space_manual_j_inputs = vec![(
        indoor.key.clone(),
        ManualJDesignInputs {
            sensible_w: Some(500.0),
            latent_w: None,
            occupants: None,
        },
    )];
    let area = indoor.floor_area_m2.expect("indoor floor area");
    let volume = indoor.volume_m3.expect("indoor volume");
    let before = building.clone();
    let manifest = hares_input::parse_zone_manifest_str(
        &format!(
            r#"schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = {}
volume_m3 = {}

[[zones]]
key = "bedroom"
conditioning = "conditioned"
floor_area_m2 = {}
volume_m3 = {}
"#,
            area / 2.0,
            volume / 2.0,
            area / 2.0,
            volume / 2.0,
        ),
        "splitting manifest",
    )
    .expect("the manifest parses");
    let err = hares_input::apply_zone_manifest(&mut building, &manifest)
        .expect_err("splitting one Manual J zone into two must fail closed");
    assert!(
        err.to_string().contains("Manual J"),
        "the error names the Manual J placement failure: {err}"
    );
    assert_eq!(
        building, before,
        "a rejected Manual J overlay must leave the building untouched"
    );
}

#[test]
fn apply_zone_manifest_rejects_new_conditioned_zone_without_manual_j_record_unchanged() {
    use hares_input::hpxml::building::ManualJDesignInputs;
    use hares_types::SpaceKind;

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut building = hares_input::parse_hpxml(
        &root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the HPXML fixture parses");
    let indoor = building
        .zones
        .iter()
        .find(|zone| zone.kind == SpaceKind::Indoor)
        .expect("one indoor zone")
        .clone();
    building.space_manual_j_inputs = vec![(
        indoor.key.clone(),
        ManualJDesignInputs {
            sensible_w: Some(500.0),
            latent_w: None,
            occupants: None,
        },
    )];
    let area = indoor.floor_area_m2.expect("indoor floor area");
    let volume = indoor.volume_m3.expect("indoor volume");
    let before = building.clone();
    let manifest = hares_input::parse_zone_manifest_str(
        &format!(
            r#"schema_version = 1

[[zones]]
key = "{}"
conditioning = "conditioned"
floor_area_m2 = {}
volume_m3 = {}

[[zones]]
key = "bedroom"
conditioning = "conditioned"
floor_area_m2 = {}
volume_m3 = {}
"#,
            indoor.key.0,
            area / 2.0,
            volume / 2.0,
            area / 2.0,
            volume / 2.0,
        ),
        "adding an uncovered conditioned zone",
    )
    .expect("the manifest parses");
    let err = hares_input::apply_zone_manifest(&mut building, &manifest)
        .expect_err("adding a conditioned zone without a Manual J record must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("bedroom") && message.contains("without a Manual J design input record"),
        "the error names the uncovered conditioned zone: {message}"
    );
    assert_eq!(
        building, before,
        "a rejected missing-Manual-J overlay must leave the building untouched"
    );
}

#[test]
fn apply_zone_manifest_rejects_keys_colliding_with_retained_legacy_auxiliary_zones() {
    use hares_types::{Conditioning, SpaceKind, ZoneKey};

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml");
    let base = hares_input::parse_hpxml(&source).expect("the HPXML fixture parses");
    let template = base
        .zones
        .iter()
        .find(|zone| zone.kind == SpaceKind::Indoor)
        .expect("one indoor zone")
        .clone();
    let indoor_area: f64 = base
        .zones
        .iter()
        .filter(|zone| zone.kind == SpaceKind::Indoor)
        .filter_map(|zone| zone.floor_area_m2)
        .sum();
    for (kind, label) in [
        (SpaceKind::Attic, "attic"),
        (SpaceKind::Garage, "garage"),
        (SpaceKind::Foundation, "foundation"),
    ] {
        let mut building = base.clone();
        let mut retained = template.clone();
        retained.key = ZoneKey::from(label);
        retained.kind = kind;
        retained.conditioning = Conditioning::Unconditioned;
        building.zones.push(retained);
        let before = building.clone();
        let manifest = hares_input::parse_zone_manifest_str(
            &format!(
                r#"schema_version = 1

[[zones]]
key = "{label}"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {indoor_area}
volume_m3 = {}
"#,
                indoor_area * 2.4384
            ),
            "colliding manifest",
        )
        .expect("the colliding manifest parses");
        let err = hares_input::apply_zone_manifest(&mut building, &manifest)
            .expect_err("a manifest key colliding with a retained legacy zone must fail closed");
        let message = err.to_string();
        assert!(
            message.contains(label)
                && message.contains("collides")
                && message.contains(&format!("legacy {label} zone")),
            "the error names the colliding key and retained legacy kind: {message}"
        );
        assert_eq!(
            building, before,
            "a rejected key collision must leave the building untouched"
        );
    }
}
