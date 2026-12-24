//! Shared winter-environment, port, and equipment-config fixtures for HVAC
//! integration test targets (`hvac_tests` and `hvac_preview_tests`).

use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
use hares_equipment::hvac::heating_config::IdealCapacityModeConfig;
use hares_equipment::{
    DuctConfig, ElectricFurnaceConfig, EquipmentConfig, HvacSetpointConfig, IdealHvacConfig,
};
use hares_types::{
    EnvironmentState, GridState, HumidityAccumulator, PortSlots, ScheduleSourceConfig,
    ThermalAccumulator, WeatherState, ZoneId, ZoneState,
};

pub fn env_with_zone_temp(temp_c: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: temp_c,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: -5.0,
            outdoor_humidity_ratio: 0.003,
            outdoor_wet_bulb_c: -6.0,
            outdoor_enthalpy_j_kg: 0.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 5.0,
            sky_temp_c: -10.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 180.0,
            mains_temp_c: 10.0,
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
        equipment_telemetry: std::collections::HashMap::new(),
        equipment_core: Default::default(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
            .single()
            .expect("valid"),
        time_res: ChronoDuration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

pub fn env_with_timestep(temp_c: f64, time_res_s: i64) -> EnvironmentState {
    let mut e = env_with_zone_temp(temp_c);
    e.time_res = ChronoDuration::seconds(time_res_s);
    e
}

pub fn ideal_hvac_config(name: &str, mode: IdealCapacityModeConfig) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            equipment_id: None,
            zone_id: Some(1),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: None,
                heating_setpoint_source: Some(ScheduleSourceConfig::DailyProfile {
                    weekday: [21.0; 24],
                    weekend: [21.0; 24],
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                cooling_setpoint_c: None,
                cooling_setpoint_source: Some(ScheduleSourceConfig::DailyProfile {
                    weekday: [26.0; 24],
                    weekend: [26.0; 24],
                    month_multipliers: [1.0; 12],
                    max_value: 1.0,
                }),
                ..HvacSetpointConfig::default()
            },
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            ideal_capacity_mode: Some(mode),
            ..IdealHvacConfig::default()
        },
    )
    .unwrap()
}

pub fn electric_furnace_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(1),
            eir: 1.0,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
            secondary_pf: None,
        },
    )
    .unwrap()
}

pub fn ports_for_zone1() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    }
}
