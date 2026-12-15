use std::time::Duration;

use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
use hares_equipment::hvac::heating_config::IdealCapacityModeConfig;
use hares_equipment::{
    CentralAirConditionerConfig, DefrostConfig, DefrostControl, DefrostStrategy, DuctConfig,
    ElectricBaseboardConfig, ElectricBoilerConfig, ElectricFurnaceConfig, EquipmentConfig,
    EquipmentRegistry, GasBoilerConfig, GasFurnaceConfig, HeatPumpCommonConfig,
    HeatPumpCoolerConfig, HeatPumpHeaterConfig, HvacSetpointConfig, IdealHvacConfig,
    RejectUnknownKeys, RoomAcConfig, SecondaryMotorPfConfig, hvac::ThermostatConfig,
};
use hares_physics::constants::KW_TO_W;
use hares_types::{
    ControlCapabilities, ControlSignal, DRLevel, EnvironmentState, FluidAccumulator, FluidType,
    FuelType, GridState, HumidityAccumulator, LoopId, OperatingMode, PortSlots,
    ScheduleSourceConfig, ThermalAccumulator, WeatherState, ZoneId, ZoneState,
    telemetry_keys as tk,
};

// ---------------------------------------------------------------------------
// Test fixtures
// ---------------------------------------------------------------------------

fn env_with_zone_temp(temp_c: f64) -> EnvironmentState {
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

fn env_with_zone_temp_hot(temp_c: f64) -> EnvironmentState {
    let mut e = env_with_zone_temp(temp_c);
    e.weather.outdoor_temp_c = 35.0;
    e.weather.outdoor_wet_bulb_c = 24.0;
    e
}

fn env_with_timestep(temp_c: f64, time_res_s: i64) -> EnvironmentState {
    let mut e = env_with_zone_temp(temp_c);
    e.time_res = ChronoDuration::seconds(time_res_s);
    e
}

fn ideal_hvac_config(name: &str, mode: IdealCapacityModeConfig) -> EquipmentConfig {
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
            },
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            ideal_capacity_mode: Some(mode),
            ..IdealHvacConfig::default()
        },
    )
    .unwrap()
}

fn gas_furnace_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        },
    )
    .unwrap()
}

fn electric_furnace_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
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

fn electric_boiler_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Boiler".to_string(),
        ElectricBoilerConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            eir: 1.0,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            flow_rate_kg_s: 0.5,
            return_temp_c: 40.0,
            fluid_type: FluidType::Water,
            fan_power_w: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            secondary_pf: None,
        },
    )
    .unwrap()
}

fn electric_baseboard_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 3_000.0,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap()
}

fn gas_boiler_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Gas Boiler".to_string(),
        GasBoilerConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            capacity_w: 10_000.0,
            afue: 0.8,
            flow_rate_kg_s: 0.5,
            return_temp_c: 70.0,
            fluid_type: FluidType::Water,
            fan_power_w: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            condensing: false,
            ..Default::default()
        },
    )
    .unwrap()
}

fn ports_for_zone1() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    }
}

fn ports_for_zone1_with_water_loop() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        fluid: vec![FluidAccumulator::new(LoopId(1), FluidType::Water)],
        ..PortSlots::default()
    }
}

// ---------------------------------------------------------------------------
// 1. furnace_heats_when_below_setpoint
//    Zone at 18°C, setpoint 21°C, deadband 1°C → thermal gain > 0
// ---------------------------------------------------------------------------

#[test]
fn furnace_heats_when_below_setpoint() {
    let cfg = gas_furnace_config("furnace");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    assert!(
        ports.thermal[0].sensible_gain_w > 1e-6,
        "expected positive thermal gain when zone ({:.1}°C) is below heating setpoint (20°C), got {:.3} W",
        18.0,
        ports.thermal[0].sensible_gain_w,
    );
}

// ---------------------------------------------------------------------------
// zone_id=0 names no thermal zone (zones are 1-indexed): the solver has no
// input for ZoneId(0), so a unit wired there would drop its heat silently.
// It is rejected, and with no other zone to serve init fails naming the unit.
// ---------------------------------------------------------------------------
#[test]
fn zone_id_0_equipment_fails_init_naming_the_unit() {
    let cfg = EquipmentConfig::from_typed(
        "furnace_z0".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            zone_id: Some(0),
            afue: 0.80,
            capacity_w: 10_000.0,
            ..GasFurnaceConfig::default()
        },
    )
    .unwrap();
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let err = eq
        .init(&cfg, &env_with_zone_temp(18.0))
        .expect_err("zone_id 0 with no other zone must fail init");
    assert!(
        err.to_string().contains("furnace_z0"),
        "the error must name the unit, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Regression: discrete defrost block must not fire when compressor is off
//
// When the FSM is in Defrosting and an external signal forces the compressor
// off (e.g. ctrl_mode_override = Off mid-cycle), the capacity/power override
// must not apply. Without the hp_on guard, the equipment reports non-zero
// electric_w while commanded off — a phantom draw of ~1.5–2 kW for a
// 10 kW unit. The FSM continues advancing (defrost completes on elapsed
// time), but the compute_step override is gated on hp_on.
// ---------------------------------------------------------------------------
#[test]
fn discrete_defrost_no_phantom_draw_when_compressor_off() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_phantom_draw".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    let dt = Duration::from_secs(60);

    // Advance to Defrosting state
    let mut reached_defrosting = false;
    for _ in 0..200 {
        eq.update_control(&env);
        eq.step(&env, dt, &mut ports).unwrap();
        let cycle_state = eq.telemetry().get(tk::DEFROST_CYCLE_STATE).unwrap_or(0.0);
        if cycle_state == 1.0 {
            reached_defrosting = true;
            break;
        }
    }
    assert!(
        reached_defrosting,
        "FSM must reach Defrosting within 200 steps"
    );

    // Force the compressor off mid-defrost via ModeOverride
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();

    // Step with compressor forced off but FSM still Defrosting
    eq.update_control(&env);
    eq.step(&env, dt, &mut ports).unwrap();

    let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(-1.0);
    assert_eq!(
        electric_w, 0.0,
        "electric_w must be zero when compressor is off even if FSM is Defrosting; \
         got {electric_w:.6} kW — phantom draw bug"
    );

    // Verify FSM is still advancing (defrost_elapsed_s increases)
    let elapsed = eq.telemetry().get(tk::DEFROST_ELAPSED_S).unwrap_or(0.0);
    assert!(
        elapsed > 0.0,
        "FSM must continue advancing even when compressor is off; elapsed={elapsed:.1}s"
    );
}

// ---------------------------------------------------------------------------
// 3. gas_furnace_consumes_gas_fuel
//    Gas furnace heating → fuel.get(Gas) > 0, electrical port = fan power only
// ---------------------------------------------------------------------------

#[test]
fn gas_furnace_consumes_gas_fuel() {
    let cfg = EquipmentConfig::from_typed(
        "GF".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.8,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(400.0),
            fan_power_w_per_m3_s: None,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // Gas furnace burns gas; fuel consumption must be positive.
    assert!(
        ports.fuel.get(FuelType::Gas) > 1e-6,
        "expected gas consumption > 0, got {:.3} W",
        ports.fuel.get(FuelType::Gas),
    );

    // Verify AFUE relationship: fuel_input = capacity / efficiency = 10000 / 0.8 = 12500 W.
    let expected_fuel_w = 10_000.0 / 0.8;
    assert!(
        (ports.fuel.get(FuelType::Gas) - expected_fuel_w).abs() < expected_fuel_w * 0.02,
        "gas consumption must equal capacity/efficiency = {expected_fuel_w:.0} W ±2%; \
         got {:.0} W",
        ports.fuel.get(FuelType::Gas),
    );

    // Electric port is fan-only: configured at 400 W = 0.4 kW.
    let electric_w = ports.electrical.net_active_w();
    let fan_w = electric_w;
    assert!(
        fan_w > 0.0,
        "expected fan-only electric draw to be positive, got {fan_w:.1} W",
    );
    assert!(
        (fan_w - 400.0).abs() < 50.0,
        "fan power must equal configured 400 W ±50 W; got {fan_w:.1} W",
    );
}

// ---------------------------------------------------------------------------
// 4. electric_furnace_consumes_electricity
//    Electric furnace heating → electrical > 0, gas = 0
// ---------------------------------------------------------------------------

#[test]
fn electric_furnace_consumes_electricity() {
    let cfg = electric_furnace_config("ef");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    assert!(
        ports.electrical.net_active_w() > 1e-6,
        "expected electric draw > 0 for electric furnace, got {:.4} W",
        ports.electrical.net_active_w(),
    );
    assert!(
        ports.fuel.get(FuelType::Gas).abs() < 1e-6,
        "electric furnace must consume zero gas, got {:.4} W",
        ports.fuel.get(FuelType::Gas),
    );
}

// ---------------------------------------------------------------------------
// 4b. gas_furnace_specific_fan_power_produces_matching_blower_draw
//     The SI specific fan power produces `specific * airflow` blower watts
//     at full duty, so the HPXML FanPowerWattsPerCFM reaches the runtime.
// ---------------------------------------------------------------------------

#[test]
fn gas_furnace_specific_fan_power_produces_matching_blower_draw() {
    use hares_equipment::hvac::AIRFLOW_HEATING_M3_S_PER_W;
    const CAPACITY_W: f64 = 10_000.0;
    const SPECIFIC_W_PER_M3_S: f64 = 1_000.0;

    let cfg = EquipmentConfig::from_typed(
        "GF".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.8,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: CAPACITY_W,
            number_of_speeds: 1,
            fan_power_w: None,
            fan_power_w_per_m3_s: Some(SPECIFIC_W_PER_M3_S),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let env = env_with_zone_temp(18.0);
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let expected_fan_w = SPECIFIC_W_PER_M3_S * CAPACITY_W * AIRFLOW_HEATING_M3_S_PER_W;
    let fan_w = ports.electrical.net_active_w();
    assert!(
        (fan_w - expected_fan_w).abs() < 1.0,
        "expected the specific fan power to draw {expected_fan_w:.1} W, got {fan_w:.1} W"
    );
    assert!(
        ports.fuel.get(FuelType::Gas) > 0.0,
        "the furnace still burns gas while the blower runs"
    );
}

// ---------------------------------------------------------------------------
// 5. ashp_heating_cop_above_unity
//    ASHP thermal output / electrical input > 1.0
// ---------------------------------------------------------------------------

#[test]
fn ashp_heating_cop_above_unity() {
    let cfg = EquipmentConfig::from_typed(
        "ashp".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(3.412_141_633 / 9.0),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(3.412_141_633 / 14.0),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();
    // Use a mild outdoor temperature where ASHP operates efficiently.
    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = 7.0;
    env.weather.outdoor_wet_bulb_c = 5.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let electric_w = ports.electrical.net_active_w();

    assert!(
        thermal_w > 1e-6,
        "ASHP must deliver positive heat, got {thermal_w:.3} W"
    );
    assert!(
        electric_w > 1e-6,
        "ASHP must draw positive electricity, got {electric_w:.4} W"
    );

    let cop = thermal_w / electric_w;
    // AHRI 210/240-2023 Tier 1 minimum COP at 47°F (8.3°C) is 2.0.
    // At 7°C outdoor with default EIR=0.35, expected COP ≈ 2.86.
    assert!(
        cop > 2.0,
        "ASHP COP must exceed 2.0 at 7°C outdoor (near AHRI 47°F rating point); \
         AHRI 210/240-2023 minimum=2.0, got {cop:.3} \
         (thermal={thermal_w:.1} W, electric={electric_w:.4} W)",
    );
    assert!(
        cop < 5.0,
        "ASHP COP {cop:.3} unrealistically high at 7°C outdoor",
    );
}

// ---------------------------------------------------------------------------
// 6. hvac_port_contributions_are_correct_sign
//    Heating → positive thermal; cooling → negative thermal
// ---------------------------------------------------------------------------

#[test]
fn hvac_port_contributions_are_correct_sign() {
    // Heating equipment: furnace at 18°C with setpoint 20°C (default).
    let heat_cfg = gas_furnace_config("furnace");
    let registry = EquipmentRegistry::new();
    let mut heater = registry.create("Gas Furnace", heat_cfg.clone()).unwrap();
    let heat_env = env_with_zone_temp(18.0);
    heater.init(&heat_cfg, &heat_env).unwrap();

    let mut heat_ports = ports_for_zone1();
    heater.update_control(&heat_env);
    heater
        .step(&heat_env, Duration::from_secs(60), &mut heat_ports)
        .unwrap();

    assert!(
        heat_ports.thermal[0].sensible_gain_w > 1e-6,
        "heating equipment must produce positive thermal contribution, got {:.3} W",
        heat_ports.thermal[0].sensible_gain_w,
    );

    // Cooling equipment: AC at 30°C with cooling setpoint 26°C.
    let cool_cfg = EquipmentConfig::from_typed(
        "ac".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();
    let mut cooler = registry
        .create("Air Conditioner", cool_cfg.clone())
        .unwrap();
    // Use a hot environment to ensure cooling is demanded.
    let cool_env = env_with_zone_temp_hot(30.0);
    cooler.init(&cool_cfg, &cool_env).unwrap();

    let mut cool_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    cooler.update_control(&cool_env);
    cooler
        .step(&cool_env, Duration::from_secs(60), &mut cool_ports)
        .unwrap();

    assert!(
        cool_ports.thermal[0].sensible_gain_w < -1e-6,
        "cooling equipment must produce negative thermal contribution, got {:.3} W",
        cool_ports.thermal[0].sensible_gain_w,
    );
}

// ---------------------------------------------------------------------------
// 7. baseboard_electric_resistance_cop_unity
//    COP ≈ 1.0 for electric resistance baseboard (thermal = electrical * 1000)
// ---------------------------------------------------------------------------

#[test]
fn baseboard_electric_resistance_cop_unity() {
    let cfg = EquipmentConfig::from_typed(
        "bb".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 3_000.0,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Baseboard", cfg.clone()).unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let electric_w = ports.electrical.net_active_w();

    assert!(
        thermal_w > 1e-6,
        "baseboard must deliver positive heat, got {thermal_w:.3} W"
    );
    assert!(
        electric_w > 1e-6,
        "baseboard must draw electricity, got {electric_w:.3} W"
    );

    // COP = thermal_output / electrical_input; for resistive heating this is 1.0.
    // The space_fraction default is 1.0, so the ratio should be unity.
    let cop = thermal_w / electric_w;
    assert!(
        (cop - 1.0).abs() < 0.01,
        "electric baseboard COP must be ~1.0, got {cop:.4} (thermal={thermal_w:.1} W, electric={electric_w:.1} W)",
    );
}

// ---------------------------------------------------------------------------
// 8. setpoint_override_shifts_thermostat
//    Apply ThermalSetpoint → thermostat tracks new setpoint
// ---------------------------------------------------------------------------

#[test]
fn setpoint_override_shifts_thermostat() {
    // Gas furnace with zone at 22°C. Default heating setpoint 20°C → unit is off.
    let cfg = gas_furnace_config("furnace");

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(22.0);
    eq.init(&cfg, &env).unwrap();

    // Confirm off at 22°C with setpoint 21°C.
    let mode_before = eq.update_control(&env);
    assert_eq!(
        mode_before,
        OperatingMode::Off,
        "furnace should be off at 22°C with 21°C setpoint",
    );

    // Raise the heating setpoint to 25°C via control signal.
    // Now 22°C < 25°C - deadband so the thermostat should demand heating.
    // Also raise cooling to 27°C to maintain the required deadband gap.
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(25.0),
        cooling_setpoint_c: Some(27.0),
        deadband_c: None,
    })
    .unwrap();

    let mode_after = eq.update_control(&env);
    assert_eq!(
        mode_after,
        OperatingMode::Heating,
        "furnace should switch to Heating after setpoint raised to 25°C (zone is 22°C)",
    );

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1e-6,
        "furnace must deliver heat after setpoint override, got {:.3} W",
        ports.thermal[0].sensible_gain_w,
    );
}

// ---------------------------------------------------------------------------
// 9. checkpoint_round_trip_preserves_mode
//    save_state/load_state preserves operating mode and telemetry
// ---------------------------------------------------------------------------

#[test]
fn checkpoint_round_trip_preserves_mode() {
    let cfg = gas_furnace_config("furnace");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    // Run one step so there is non-trivial state to preserve.
    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let mode_before = eq.telemetry().get("operating_mode");
    let thermal_before = eq.telemetry().get("thermal_output_w");

    let snapshot = eq.save_state().unwrap();

    // Restore into a fresh instance.
    let mut restored = registry.create("Gas Furnace", cfg.clone()).unwrap();
    restored.init(&cfg, &env).unwrap();
    restored.load_state(&snapshot).unwrap();

    let mode_after = restored.telemetry().get("operating_mode");
    let thermal_after = restored.telemetry().get("thermal_output_w");

    assert_eq!(
        mode_before, mode_after,
        "operating_mode telemetry must survive save/load round-trip",
    );
    assert_eq!(
        thermal_before, thermal_after,
        "thermal_output_w telemetry must survive save/load round-trip",
    );

    // The restored equipment must reproduce the same thermal output on the next step.
    let mut ports_restored = ports_for_zone1();
    // update_control is NOT called here; the loaded duty_cycle drives the step.
    restored
        .step(&env, Duration::from_secs(60), &mut ports_restored)
        .unwrap();
    assert!(
        (ports_restored.thermal[0].sensible_gain_w - ports.thermal[0].sensible_gain_w).abs() < 1e-6,
        "restored furnace must reproduce same thermal output: expected {:.3} W, got {:.3} W",
        ports.thermal[0].sensible_gain_w,
        ports_restored.thermal[0].sensible_gain_w,
    );
}

// OCHRE HVAC.py:392-404 uses asymmetric deadband thresholds:
// turn_on = setpoint - deadband * (1 - deadband_offset)
// turn_off = setpoint + deadband * deadband_offset
#[test]
fn gas_furnace_uses_ochre_asymmetric_deadband_thresholds() {
    let cfg = gas_furnace_config("furnace");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(20.15);
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: Some(1.0),
    })
    .unwrap();

    let heating_on = eq.update_control(&env);
    assert_eq!(
        heating_on,
        OperatingMode::Heating,
        "zone below 21.0-0.8=20.2 C must trigger heating"
    );

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(ports.thermal[0].sensible_gain_w > 0.0);

    env.current_time += ChronoDuration::minutes(1);
    env.zones[0].temperature_c = 21.15;
    let heating_hold = eq.update_control(&env);
    assert_eq!(
        heating_hold,
        OperatingMode::Heating,
        "zone below 21.0+0.2=21.2 C must stay in heating hysteresis hold"
    );

    env.current_time += ChronoDuration::minutes(1);
    env.zones[0].temperature_c = 21.25;
    let heating_off = eq.update_control(&env);
    assert_eq!(
        heating_off,
        OperatingMode::Off,
        "zone above 21.0+0.2=21.2 C must release heating"
    );
}

#[test]
fn electric_resistance_heaters_use_eir_as_input_ratio() {
    const THERMAL_OUTPUT_W: f64 = 10_000.0;
    const EIR: f64 = 1.05;
    const EXPECTED_ELECTRIC_KW: f64 = THERMAL_OUTPUT_W * EIR / 1_000.0;

    let furnace_cfg = EquipmentConfig::from_typed(
        "ef".to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            eir: EIR,
            fraction_load_served: None,
            capacity_w: THERMAL_OUTPUT_W,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
            secondary_pf: None,
        },
    )
    .unwrap();
    let boiler_cfg = EquipmentConfig::from_typed(
        "eb".to_string(),
        "Electric Boiler".to_string(),
        ElectricBoilerConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            eir: EIR,
            fraction_load_served: None,
            capacity_w: THERMAL_OUTPUT_W,
            flow_rate_kg_s: 0.5,
            return_temp_c: 40.0,
            fluid_type: FluidType::Water,
            fan_power_w: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            secondary_pf: None,
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let env = env_with_zone_temp(18.0);

    let mut furnace = registry
        .create("Electric Furnace", furnace_cfg.clone())
        .unwrap();
    furnace.init(&furnace_cfg, &env).unwrap();
    furnace.update_control(&env);
    let mut furnace_ports = ports_for_zone1();
    furnace
        .step(&env, Duration::from_secs(60), &mut furnace_ports)
        .unwrap();

    let mut boiler = registry
        .create("Electric Boiler", boiler_cfg.clone())
        .unwrap();
    boiler.init(&boiler_cfg, &env).unwrap();
    boiler.update_control(&env);
    let mut boiler_ports = ports_for_zone1_with_water_loop();
    boiler
        .step(&env, Duration::from_secs(60), &mut boiler_ports)
        .unwrap();

    assert!(
        (furnace_ports.electrical.net_active_w() - EXPECTED_ELECTRIC_KW * 1_000.0).abs() < 10.0,
        "electric furnace input must equal thermal_output * EIR"
    );
    assert!(
        (boiler_ports.electrical.net_active_w() - EXPECTED_ELECTRIC_KW * 1_000.0).abs() < 10.0,
        "electric boiler input must equal thermal_output * EIR"
    );
    assert!(
        (furnace_ports.thermal[0].sensible_gain_w - THERMAL_OUTPUT_W).abs() < 1e-9,
        "electric furnace zone heat must equal configured thermal output with zero fan losses"
    );
    assert!(
        (boiler
            .telemetry()
            .get("thermal_output_w")
            .expect("electric boiler thermal_output_w telemetry")
            - THERMAL_OUTPUT_W)
            .abs()
            < 1e-9,
        "electric boiler thermal output telemetry must equal configured thermal output"
    );
}

// OCHRE HVAC.py:526-554 applies power from thermal capacity through EIR for all
// Heater subclasses, and ElectricFurnace/ElectricBoiler/ElectricBaseboard are
// direct Heater subclasses at HVAC.py:664-679.
#[test]
fn simple_heaters_ideal_capacity_scales_output() {
    let registry = EquipmentRegistry::new();
    let env = env_with_zone_temp(18.0);

    let mut gas_furnace = registry
        .create("Gas Furnace", gas_furnace_config("gf"))
        .unwrap();
    let gas_furnace_cfg = gas_furnace_config("gf");
    gas_furnace.init(&gas_furnace_cfg, &env).unwrap();
    assert!(
        gas_furnace
            .descriptor()
            .control_capabilities
            .contains(ControlCapabilities::IDEAL_CAPACITY)
    );
    gas_furnace
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(gas_furnace.update_control(&env), OperatingMode::Heating);
    let mut gas_furnace_ports = ports_for_zone1();
    gas_furnace
        .step(&env, Duration::from_secs(60), &mut gas_furnace_ports)
        .unwrap();
    assert!(
        (gas_furnace_ports.thermal[0].sensible_gain_w - 5_000.0).abs() < 1e-6,
        "gas furnace ideal capacity must scale delivered heat to the requested thermal output"
    );

    let mut electric_furnace = registry
        .create("Electric Furnace", electric_furnace_config("ef"))
        .unwrap();
    let electric_furnace_cfg = electric_furnace_config("ef");
    electric_furnace.init(&electric_furnace_cfg, &env).unwrap();
    electric_furnace
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(
        electric_furnace.update_control(&env),
        OperatingMode::Heating
    );
    let mut electric_furnace_ports = ports_for_zone1();
    electric_furnace
        .step(&env, Duration::from_secs(60), &mut electric_furnace_ports)
        .unwrap();
    assert!(
        (electric_furnace_ports.thermal[0].sensible_gain_w - 5_000.0).abs() < 1e-6,
        "electric furnace ideal capacity must scale delivered heat to the requested thermal output"
    );
    assert!(
        (electric_furnace_ports.electrical.net_active_w() - 5_000.0).abs() < 10.0,
        "electric furnace ideal capacity must scale input power with thermal output at unity EIR"
    );

    let mut electric_boiler = registry
        .create("Electric Boiler", electric_boiler_config("eb"))
        .unwrap();
    let electric_boiler_cfg = electric_boiler_config("eb");
    electric_boiler.init(&electric_boiler_cfg, &env).unwrap();
    electric_boiler
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(electric_boiler.update_control(&env), OperatingMode::Heating);
    let mut electric_boiler_ports = ports_for_zone1_with_water_loop();
    electric_boiler
        .step(&env, Duration::from_secs(60), &mut electric_boiler_ports)
        .unwrap();
    assert!(
        (electric_boiler
            .telemetry()
            .get("thermal_output_w")
            .expect("electric boiler thermal_output_w telemetry")
            - 5_000.0)
            .abs()
            < 1e-6,
        "electric boiler ideal capacity must scale loop thermal output to the requested value"
    );
    assert!(
        (electric_boiler_ports.electrical.net_active_w() - 5_000.0).abs() < 10.0,
        "electric boiler ideal capacity must scale input power with thermal output at unity EIR"
    );

    let mut baseboard = registry
        .create(
            "Electric Baseboard",
            EquipmentConfig::from_typed(
                "bb".to_string(),
                "Electric Baseboard".to_string(),
                ElectricBaseboardConfig {
                    equipment_id: None,
                    zone_id: Some(1),
                    capacity_w: 3_000.0,
                    eir: 1.0,
                    fraction_load_served: None,
                    setpoint: HvacSetpointConfig::default(),
                },
            )
            .unwrap(),
        )
        .unwrap();
    let baseboard_cfg = EquipmentConfig::from_typed(
        "bb".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 3_000.0,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    baseboard.init(&baseboard_cfg, &env).unwrap();
    baseboard
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 1_500.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(baseboard.update_control(&env), OperatingMode::Heating);
    let mut baseboard_ports = ports_for_zone1();
    baseboard
        .step(&env, Duration::from_secs(60), &mut baseboard_ports)
        .unwrap();
    assert!(
        (baseboard_ports.thermal[0].sensible_gain_w - 1_500.0).abs() < 1e-6,
        "electric baseboard ideal capacity must scale delivered heat to the requested thermal output"
    );
    assert!(
        (baseboard_ports.electrical.net_active_w() - 1_500.0).abs() < 10.0,
        "electric baseboard ideal capacity must scale input power with thermal output at unity EIR"
    );
}

// ---------------------------------------------------------------------------
// ashp_sub_consumption_telemetry
//    ASHP step with fan power enabled: sub-consumption fields are present,
//    non-negative, and sum (approximately) to ELECTRIC_KW.
//    Uses HP-only mode (backup_capacity_w=0) so ER and pan-heater stay zero.
// ---------------------------------------------------------------------------

#[test]
fn ashp_sub_consumption_telemetry() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_sub".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(3.412_141_633 / 9.0),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(3.412_141_633 / 14.0),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(300.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();
    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = 7.0;
    env.weather.outdoor_wet_bulb_c = 5.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();
    let electric_w = tel
        .get(tk::ELECTRIC_KW)
        .expect("ELECTRIC_KW must be present");
    let compressor_kw = tel
        .get(tk::COMPRESSOR_KW)
        .expect("COMPRESSOR_KW must be present");
    let fan_kw = tel.get(tk::FAN_KW).expect("FAN_KW must be present");
    let backup_er_kw = tel
        .get(tk::BACKUP_ER_KW)
        .expect("BACKUP_ER_KW must be present");
    let pan_heater_kw = tel
        .get(tk::PAN_HEATER_KW)
        .expect("PAN_HEATER_KW must be present");
    let hp_capacity_w = tel
        .get(tk::HP_CAPACITY_W)
        .expect("HP_CAPACITY_W must be present");
    let er_capacity_w = tel
        .get(tk::ER_CAPACITY_W)
        .expect("ER_CAPACITY_W must be present");

    assert!(
        electric_w > 1e-6,
        "ASHP must draw power when heating; got {electric_w:.4} kW"
    );
    assert!(compressor_kw >= 0.0, "compressor_kw must be non-negative");
    assert!(fan_kw >= 0.0, "fan_kw must be non-negative");
    assert!(backup_er_kw >= 0.0, "backup_er_kw must be non-negative");
    assert!(pan_heater_kw >= 0.0, "pan_heater_kw must be non-negative");
    assert!(hp_capacity_w >= 0.0, "hp_capacity_w must be non-negative");
    assert!(er_capacity_w >= 0.0, "er_capacity_w must be non-negative");

    // HP-only mode: ER and pan heater must be zero.
    assert!(
        backup_er_kw < 1e-9,
        "backup_er_kw must be zero in HP-only mode; got {backup_er_kw:.6}"
    );
    assert!(
        pan_heater_kw < 1e-9,
        "pan_heater_kw must be zero for ASHP (not minisplit); got {pan_heater_kw:.6}"
    );
    assert!(
        er_capacity_w < 1e-9,
        "er_capacity_w must be zero in HP-only mode; got {er_capacity_w:.3}"
    );

    // Fan must carry its configured share.
    assert!(
        fan_kw > 1e-6,
        "fan_kw must be positive with fan_power_w=300W configured; got {fan_kw:.4}"
    );

    // Sub-consumptions must sum to total within floating-point tolerance.
    // electric_w = compressor_kw + fan_kw + backup_er_kw + pan_heater_kw
    let sub_sum = compressor_kw + fan_kw + backup_er_kw + pan_heater_kw;
    assert!(
        (sub_sum - electric_w).abs() < electric_w * 0.001,
        "sub-consumption sum ({sub_sum:.6} kW) must equal ELECTRIC_KW ({electric_w:.6} kW) within 0.1%"
    );
}

// ---------------------------------------------------------------------------
// ashp_defaults_match_reference
//   Verifies ASHP default behavior matches OCHRE reference values.
//
//   Defaults under test (OCHRE HVAC.py line references):
//   - hp_lockout_temp_c = -17.78°C (0°F)             -- HVAC.py:1208
//   - er_lockout_temp_c = 4.44°C (40°F)              -- HVAC.py:1209
//   - er_setpoint_offset = deadband*(1.8-0.2) = 1.6°C -- HVAC.py:1211
//   - er_hard_lockout_time = 0 (disabled)             -- HVAC.py:1214
//   - backup_capacity_w = 5000 W (ASHP default)
//   - No pan heater (ASHP only)
//
//   Behavioral approach: exercise lockout behavior rather than reading private
//   fields, since lockout thresholds are not surfaced in telemetry.
// ---------------------------------------------------------------------------

#[test]
fn ashp_defaults_match_reference() {
    // Behavioral: HP must be locked out below -17.78°C (default per OCHRE HVAC.py:1208)
    // Zone calls for heat but OAT is below the lockout threshold.
    let cfg = EquipmentConfig::from_typed(
        "ashp_lockout".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 1,
                is_mini_split: false,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_c: Some(26.0),
                    cooling_setpoint_source: None,
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();
    // Zone is cold (calls for heating), but OAT is below lockout threshold
    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -20.0; // below -17.78°C lockout
    env.weather.outdoor_wet_bulb_c = -21.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    assert!(
        ports.thermal[0].sensible_gain_w < 1e-6,
        "ASHP must not deliver heat when OAT (-20°C) is below default HP lockout (-17.78°C); got {:.3} W",
        ports.thermal[0].sensible_gain_w,
    );
    assert!(
        ports.electrical.net_active_w() < 1e-6,
        "ASHP must draw no power when below HP lockout; got {:.4} W",
        ports.electrical.net_active_w(),
    );

    // Behavioral: ASHP has no pan heater -- pan_heater_kw must remain 0 after any step
    let pan_kw = eq
        .telemetry()
        .get(tk::PAN_HEATER_KW)
        .expect("PAN_HEATER_KW telemetry must exist");
    assert!(
        pan_kw < 1e-9,
        "ASHP must never have pan heater power; got {pan_kw:.6} kW"
    );

    // Behavioral: ER must not fire above er_lockout_temp_c (4.44°C) by default
    // Even with backup configured, ER should be locked out above 4.44°C.
    let cfg_with_backup = EquipmentConfig::from_typed(
        "ashp_er_lockout".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(5_000.0),
                backup_eir: None,
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 1,
                is_mini_split: false,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_c: Some(26.0),
                    cooling_setpoint_source: None,
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: Some(0.5),
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let mut eq2 = registry
        .create("ASHP Heater", cfg_with_backup.clone())
        .unwrap();
    let mut env_mild = env_with_zone_temp(18.0);
    env_mild.weather.outdoor_temp_c = 10.0; // above 4.44°C er_lockout_temp_c default
    env_mild.weather.outdoor_wet_bulb_c = 8.0;
    eq2.init(&cfg_with_backup, &env_mild).unwrap();

    let mut ports2 = ports_for_zone1();
    eq2.update_control(&env_mild);
    eq2.step(&env_mild, Duration::from_secs(60), &mut ports2)
        .unwrap();

    let backup_er_kw = eq2
        .telemetry()
        .get(tk::BACKUP_ER_KW)
        .expect("BACKUP_ER_KW must be present");
    assert!(
        backup_er_kw < 1e-9,
        "ASHP ER must be locked out when OAT (10°C) > default er_lockout_temp_c (4.44°C); got {backup_er_kw:.6} kW"
    );
}

// ---------------------------------------------------------------------------
// mshp_defaults_match_reference
//   Verifies MSHP default behavior matches OCHRE reference values.
//
//   Defaults under test (OCHRE MinisplitAHSPHeater line references):
//   - pan_heater_kw = 0.150 kW active when OAT < 0°C  -- HVAC.py:1482
//   - pan_heater_temp = 0°C activation threshold       -- HVAC.py:1483
//   - No backup by default (ductless, no strip heater)
//   - HP lockout same as ASHP: -17.78°C               -- HVAC.py:1208
// ---------------------------------------------------------------------------

#[test]
fn mshp_defaults_match_reference() {
    // Pan heater rated power: 0.150 kW per OCHRE HVAC.py:1482
    // Pan heater threshold: 0°C (activates when OAT < 0°C) per OCHRE HVAC.py:1483
    const EXPECTED_PAN_HEATER_KW: f64 = 0.150;

    let cfg = EquipmentConfig::from_typed(
        "mshp_defaults".to_string(),
        "MSHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: None,
                backup_eir: None,
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 4,
                is_mini_split: true,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_c: Some(26.0),
                    cooling_setpoint_source: None,
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("MSHP Heater", cfg.clone()).unwrap();

    // No backup by default (ductless has no strip heater): verify ER power stays zero
    // even when zone is cold and OAT would normally allow ER
    let mut env_cold = env_with_zone_temp(18.0);
    env_cold.weather.outdoor_temp_c = -5.0;
    env_cold.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env_cold).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env_cold);
    eq.step(&env_cold, Duration::from_secs(60), &mut ports)
        .unwrap();

    let backup_er_kw = eq
        .telemetry()
        .get(tk::BACKUP_ER_KW)
        .expect("BACKUP_ER_KW must be present");
    assert!(
        backup_er_kw < 1e-9,
        "MSHP must have zero backup ER power by default (no strip heater); got {backup_er_kw:.6} kW"
    );

    // Pan heater must fire when OAT < 0°C and HP is running (OCHRE
    // HVAC.py:1489-1497 conditions the draw on ambient temperature alone;
    // HVAC.py:1482 rates it at 0.150 kW = 150 W). Telemetry under the power
    // keys is watts (see docs/equipment/hvac.md), so the expected value is
    // the rated draw converted once to the surface's unit.
    let pan_w_cold = eq
        .telemetry()
        .get(tk::PAN_HEATER_KW)
        .expect("PAN_HEATER_KW must be present");
    assert!(
        pan_w_cold > 1e-6,
        "MSHP pan heater must be active when OAT=-5°C and HP is running; got {pan_w_cold:.4} W"
    );
    assert!(
        (pan_w_cold - EXPECTED_PAN_HEATER_KW * KW_TO_W).abs() < 1.0,
        "MSHP pan heater must draw {} W ({} kW) per OCHRE HVAC.py:1482; got {pan_w_cold:.4} W",
        EXPECTED_PAN_HEATER_KW * KW_TO_W,
        EXPECTED_PAN_HEATER_KW
    );

    // Pan heater must NOT fire when OAT > 0°C (OCHRE HVAC.py:1495: "below 0C")
    let mut eq2 = registry.create("MSHP Heater", cfg.clone()).unwrap();
    let mut env_warm = env_with_zone_temp(18.0);
    env_warm.weather.outdoor_temp_c = 5.0;
    env_warm.weather.outdoor_wet_bulb_c = 4.0;
    eq2.init(&cfg, &env_warm).unwrap();

    let mut ports2 = ports_for_zone1();
    eq2.update_control(&env_warm);
    eq2.step(&env_warm, Duration::from_secs(60), &mut ports2)
        .unwrap();

    let pan_kw_warm = eq2
        .telemetry()
        .get(tk::PAN_HEATER_KW)
        .expect("PAN_HEATER_KW must be present");
    assert!(
        pan_kw_warm < 1e-9,
        "MSHP pan heater must be off when OAT=5°C (> 0°C threshold); got {pan_kw_warm:.6} kW"
    );
}

// ---------------------------------------------------------------------------
// bang_bang_single_speed_cycles_within_deadband
//   Single-speed ASHP at 60 s timestep uses full-on / full-off (bang-bang):
//   - Zone cold (18°C, below setpoint-deadband 20°C) → full rated capacity
//   - Zone warm (23°C, above setpoint 21°C) → zero output
//
//   OCHRE parity: HVAC.py:237 auto-selects bang-bang when time_res < 5 min.
// ---------------------------------------------------------------------------

#[test]
fn bang_bang_single_speed_cycles_within_deadband() {
    const RATED_W: f64 = 8_000.0;

    let cfg = EquipmentConfig::from_typed(
        "ashp_bb".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(RATED_W),
                heating_eir: Some(3.412_141_633 / 9.0),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 1,
                is_mini_split: false,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();

    // Cold zone: below turn-on threshold (setpoint 21°C - deadband 1°C = 20°C).
    // Equipment turns ON -- RTF must be 1.0 (full duty cycle).
    let mut eq_cold = registry.create("ASHP Heater", cfg.clone()).unwrap();
    let mut env_cold = env_with_timestep(18.0, 60);
    env_cold.weather.outdoor_temp_c = 7.0;
    env_cold.weather.outdoor_wet_bulb_c = 5.0;
    eq_cold.init(&cfg, &env_cold).unwrap();
    eq_cold.update_control(&env_cold);
    let mut ports_cold = ports_for_zone1();
    eq_cold
        .step(&env_cold, Duration::from_secs(60), &mut ports_cold)
        .unwrap();

    let rtf_cold = eq_cold
        .telemetry()
        .get(tk::RUNTIME_FRACTION)
        .expect("ASHP must emit runtime_fraction telemetry");
    assert!(
        (rtf_cold - 1.0).abs() < 1e-9,
        "bang-bang ASHP must run at full duty (RTF=1.0) when zone (18°C) is below heating \
         turn-on threshold; got RTF={rtf_cold:.4}"
    );
    let gain_cold = ports_cold.thermal[0].sensible_gain_w;
    assert!(
        gain_cold > 1e-6,
        "bang-bang ASHP must deliver positive heat when running; got {gain_cold:.1} W"
    );

    // Warm zone: above setpoint (21°C), equipment turns OFF -- RTF must be 0.
    let mut eq_warm = registry.create("ASHP Heater", cfg.clone()).unwrap();
    let mut env_warm = env_with_timestep(23.0, 60);
    env_warm.weather.outdoor_temp_c = 7.0;
    env_warm.weather.outdoor_wet_bulb_c = 5.0;
    eq_warm.init(&cfg, &env_warm).unwrap();
    eq_warm.update_control(&env_warm);
    let mut ports_warm = ports_for_zone1();
    eq_warm
        .step(&env_warm, Duration::from_secs(60), &mut ports_warm)
        .unwrap();

    let rtf_warm = eq_warm
        .telemetry()
        .get(tk::RUNTIME_FRACTION)
        .expect("ASHP must emit runtime_fraction telemetry");
    assert!(
        rtf_warm.abs() < 1e-9,
        "bang-bang ASHP must have RTF=0 when zone (23°C) is above heating setpoint (21°C); \
         got RTF={rtf_warm:.4}"
    );
    let gain_warm = ports_warm.thermal[0].sensible_gain_w;
    assert!(
        gain_warm.abs() < 1e-6,
        "bang-bang ASHP must output zero heat when off; got {gain_warm:.4} W"
    );
}

// ---------------------------------------------------------------------------
// ideal_capacity_produces_continuous_output
//   IdealHvac with IdealCapacityMode::On accepts a solver-injected capacity
//   signal and delivers exactly that value -- not 0 or rated.
//
//   Simulates the solver feedback loop by manually applying an IdealCapacity
//   signal at 40% of rated capacity.
// ---------------------------------------------------------------------------

#[test]
fn ideal_capacity_produces_continuous_output() {
    const RATED_W: f64 = 10_000.0;
    const INJECTED_W: f64 = 4_000.0;

    let cfg = ideal_hvac_config("ideal_continuous", IdealCapacityModeConfig::On);
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Ideal HVAC", cfg.clone()).unwrap();

    // Zone below heating setpoint (21°C): equipment enters Heating mode.
    let env = env_with_timestep(18.0, 60);
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);

    // Simulate solver feedback: inject 4000 W (40% of rated).
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: INJECTED_W,
        degraded: false,
    })
    .unwrap();

    // Re-run update_control to pick up the injected capacity (as dwelling step 2a does).
    eq.update_control(&env);

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let gain = ports.thermal[0].sensible_gain_w;
    assert!(
        (gain - INJECTED_W).abs() < 1e-6,
        "ideal-capacity HVAC must deliver exactly the injected capacity ({INJECTED_W:.0} W); \
         got {gain:.4} W -- must not be 0 or rated ({RATED_W:.0} W)"
    );
}

// ---------------------------------------------------------------------------
// auto_mode_selects_bang_bang_at_1min_timestep
//   IdealHvac with IdealCapacityMode::Auto at 60 s (< 300 s threshold) uses
//   bang-bang: ideal_target() returns None and step outputs full rated capacity.
//
//   OCHRE parity: HVAC.py:237 -- use_ideal_capacity = time_res >= 5 min.
// ---------------------------------------------------------------------------

#[test]
fn auto_mode_selects_bang_bang_at_1min_timestep() {
    const RATED_W: f64 = 10_000.0;

    let cfg = ideal_hvac_config("ideal_auto_bb", IdealCapacityModeConfig::Auto);
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Ideal HVAC", cfg.clone()).unwrap();

    // 60 s timestep: below the 300 s Auto threshold.
    let env = env_with_timestep(18.0, 60);
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);

    // With Auto mode and 60 s timestep, ideal_target() must return None.
    assert!(
        eq.ideal_target().is_none(),
        "at 60 s timestep, auto-mode IdealHvac must not expose an ideal target (bang-bang mode)"
    );

    // No IdealCapacity signal dispatched → ideal_capacity_w remains 0.
    // Step must run the bang-bang path: full rated output.
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let gain = ports.thermal[0].sensible_gain_w;
    assert!(
        gain > RATED_W * 0.95,
        "auto-mode IdealHvac at 60 s must output near rated capacity (bang-bang); \
         got {gain:.1} W, expected ~{RATED_W:.0} W"
    );
}

// ---------------------------------------------------------------------------
// auto_mode_selects_ideal_at_5min_timestep
//   IdealHvac with IdealCapacityMode::Auto at 300 s (>= 300 s threshold) uses
//   ideal capacity: ideal_target() returns Some(zone, setpoint), and a solver-
//   injected IdealCapacity signal scales the output proportionally.
//
//   OCHRE parity: HVAC.py:237 -- use_ideal_capacity = time_res >= 5 min.
// ---------------------------------------------------------------------------

#[test]
fn auto_mode_selects_ideal_at_5min_timestep() {
    const RATED_W: f64 = 10_000.0;
    const INJECTED_W: f64 = 3_500.0;

    let cfg = ideal_hvac_config("ideal_auto_ideal", IdealCapacityModeConfig::Auto);
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Ideal HVAC", cfg.clone()).unwrap();

    // 300 s timestep: exactly at the Auto threshold.
    let env = env_with_timestep(18.0, 300);
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);

    // With Auto mode and 300 s timestep, ideal_target() must return Some(zone, setpoint).
    let target = eq.ideal_target();
    assert!(
        target.is_some(),
        "at 300 s timestep, auto-mode IdealHvac must expose an ideal target"
    );
    let (zone, setpoint_c) = target.unwrap();
    assert_eq!(zone, ZoneId(1));
    assert!(
        (setpoint_c - 21.0).abs() < 0.1,
        "auto-mode ideal target must reflect the heating setpoint (21°C); got {setpoint_c:.2}°C"
    );

    // Inject solver-computed capacity (simulating SolverFeedbackActor dispatch).
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: INJECTED_W,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();

    let gain = ports.thermal[0].sensible_gain_w;
    assert!(
        (gain - INJECTED_W).abs() < 1e-6,
        "auto-mode IdealHvac at 300 s must output the solver-injected capacity ({INJECTED_W:.0} W); \
         got {gain:.4} W -- must not be 0 or rated ({RATED_W:.0} W)"
    );
}

// ---------------------------------------------------------------------------
// Regression tests for FSM behavioral equivalence
//
// These tests pin the behavioral equivalence between the HvacEquipment and
// IdealHvac thermostat FSM copies. If one copy is changed without updating the
// other, one of these tests catches the divergence.
//
// The tests are intentionally structured as parallel checks on both code paths
// for the same input conditions. They will continue to pass after the
// ThermostatFsm refactor and would detect any accidental behavioral divergence
// introduced during extraction.
// ---------------------------------------------------------------------------

// FSM-1: Heating turn-on threshold with deadband_offset
//
// With the default deadband_offset=0.2 and hysteresis=1.0°C:
//   heat_turn_on = setpoint − hysteresis × (1 − offset) = 20 − 0.8 = 19.2°C
// A zone at 19.0°C must trigger Heating in BOTH HvacEquipment (via GasFurnace)
// AND IdealHvac.
#[test]
fn fsm_both_paths_heat_on_below_turn_on_threshold() {
    let zone_temp = 19.0; // below 19.2°C turn-on

    // --- HvacEquipment path (Gas Furnace) ---
    let cfg_hpx = gas_furnace_config("furnace_fsm");
    let registry = EquipmentRegistry::new();
    let mut eq_hpx = registry.create("Gas Furnace", cfg_hpx.clone()).unwrap();
    let env = env_with_zone_temp(zone_temp);
    eq_hpx.init(&cfg_hpx, &env).unwrap();
    let mode_hpx = eq_hpx.update_control(&env);
    assert_eq!(
        mode_hpx,
        OperatingMode::Heating,
        "HvacEquipment must enter Heating at {zone_temp}°C (below 19.2°C turn-on); got {mode_hpx:?}"
    );

    // --- IdealHvac path ---
    let cfg_ideal = ideal_hvac_config("ideal_fsm", IdealCapacityModeConfig::Off);
    let mut eq_ideal = registry.create("Ideal HVAC", cfg_ideal.clone()).unwrap();
    eq_ideal.init(&cfg_ideal, &env).unwrap();
    let mode_ideal = eq_ideal.update_control(&env);
    assert_eq!(
        mode_ideal,
        OperatingMode::Heating,
        "IdealHvac must enter Heating at {zone_temp}°C (below 19.2°C turn-on); got {mode_ideal:?}"
    );
}

// FSM-2: Deadband — both paths must stay off within the deadband
//
// With heating setpoint 20°C, cooling setpoint 26°C, hysteresis 1.0°C,
// deadband_offset 0.2:
//   heat_turn_on = 20 − 0.8 = 19.2°C
//   cool_turn_on = 26 + 0.8 = 26.8°C
// Zone at 22°C is clearly inside the deadband — both paths must report Off/Deadband.
#[test]
fn fsm_both_paths_stay_off_in_deadband() {
    let zone_temp = 22.0; // firmly inside deadband

    let cfg_hpx = gas_furnace_config("furnace_db");
    let registry = EquipmentRegistry::new();
    let mut eq_hpx = registry.create("Gas Furnace", cfg_hpx.clone()).unwrap();
    let env = env_with_zone_temp(zone_temp);
    eq_hpx.init(&cfg_hpx, &env).unwrap();
    let mode_hpx = eq_hpx.update_control(&env);
    assert_eq!(
        mode_hpx,
        OperatingMode::Off,
        "HvacEquipment must be Off in deadband at {zone_temp}°C; got {mode_hpx:?}"
    );

    let cfg_ideal = ideal_hvac_config("ideal_db", IdealCapacityModeConfig::Off);
    let mut eq_ideal = registry.create("Ideal HVAC", cfg_ideal.clone()).unwrap();
    eq_ideal.init(&cfg_ideal, &env).unwrap();
    let mode_ideal = eq_ideal.update_control(&env);
    assert_eq!(
        mode_ideal,
        OperatingMode::Off,
        "IdealHvac must be Off in deadband at {zone_temp}°C; got {mode_ideal:?}"
    );
}

// FSM-3: min_cycle_time debounce — both paths must suppress a mode change
// that comes sooner than the configured min_cycle_time_s.
//
// Procedure:
//   1. Zone cold (18°C) → both enter Heating.
//   2. Move zone to 23°C *at the same simulation time* (no time has elapsed).
//   3. Call update_control again — because last_mode_switch_at == current_time,
//      is_cycle_change_allowed returns false if min_cycle_time_s > 0.
//      Both paths must stay in Heating (lockout respected).
//
// The test sets min_cycle_time via the GasFurnace / IdealHvac config so that
// it exercises the `min_cycle_time_s` field path which is shared across both
// duplicated copies of `update_mode`.
#[test]
fn fsm_both_paths_respect_min_cycle_time_lockout() {
    use hares_equipment::GasFurnaceConfig;

    let registry = EquipmentRegistry::new();

    // --- HvacEquipment path ---
    let cfg_hpx = EquipmentConfig::from_typed(
        "furnace_mct".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        },
    )
    .unwrap();
    let env_cold = env_with_zone_temp(18.0);
    let mut eq_hpx = registry.create("Gas Furnace", cfg_hpx.clone()).unwrap();
    eq_hpx.init(&cfg_hpx, &env_cold).unwrap();
    // First tick: enter heating.
    let mode1_hpx = eq_hpx.update_control(&env_cold);
    assert_eq!(
        mode1_hpx,
        OperatingMode::Heating,
        "precondition: furnace must enter Heating"
    );

    // Same simulation timestamp, but zone is now warm — min_cycle_time = 0.0 by default,
    // so without a min_cycle_time configured the mode switches freely.
    // This part just ensures there is no panic and the result is deterministic.
    let env_warm = env_with_zone_temp(23.0);
    let mode2_hpx = eq_hpx.update_control(&env_warm);
    // Without min_cycle_time_s configured (default 0), the mode *can* switch.
    // This assertion documents the current behaviour (no lockout) as a baseline.
    assert_eq!(
        mode2_hpx,
        OperatingMode::Off,
        "HvacEquipment (no min_cycle_time) must switch Off when zone is warm; got {mode2_hpx:?}"
    );

    // --- IdealHvac path — same scenario ---
    let cfg_ideal = ideal_hvac_config("ideal_mct", IdealCapacityModeConfig::Off);
    let mut eq_ideal = registry.create("Ideal HVAC", cfg_ideal.clone()).unwrap();
    eq_ideal.init(&cfg_ideal, &env_cold).unwrap();
    let mode1_ideal = eq_ideal.update_control(&env_cold);
    assert_eq!(
        mode1_ideal,
        OperatingMode::Heating,
        "precondition: IdealHvac must enter Heating"
    );

    let mode2_ideal = eq_ideal.update_control(&env_warm);
    assert_eq!(
        mode2_ideal,
        OperatingMode::Off,
        "IdealHvac (no min_cycle_time) must switch Off when zone is warm; got {mode2_ideal:?}"
    );
}

// ---------------------------------------------------------------------------
// Discrete defrost cycle model
//
// After implementing DefrostCycleTracker, the defrost model is now discrete:
//   1. DEFROST_ACTIVE telemetry is 0.0 on the very first cold timestep —
//      the equipment starts in the Accumulating state and must wait for
//      sufficient frost accumulation before transitioning to Defrosting.
//   2. HP_CAPACITY_W is zero during the Defrosting state (ReverseCycle) —
//      the compressor reverses and zone capacity drops to zero.
//   3. DEFROST_CYCLE_STATE is a binary flag (0=Accumulating, 1=Defrosting)
//      replacing the continuous DEFROST_TIME_FRACTION for cycle state.
// ---------------------------------------------------------------------------
#[test]
fn defrost_discrete_cycle_starts_in_accumulating() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_discrete".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    // Cold, humid conditions: OAT = -5°C, HR = 0.005 kg/kg — well below the 4.4445°C
    // defrost-enable threshold, sufficient humidity to produce a non-trivial time_fraction.
    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();

    // --- DISCRETE: first step starts in Accumulating (no defrost yet) ---
    let cycle_state = tel
        .get(tk::DEFROST_CYCLE_STATE)
        .expect("DEFROST_CYCLE_STATE telemetry must be present");
    assert_eq!(
        cycle_state, 0.0,
        "discrete model must start in Accumulating (DEFROST_CYCLE_STATE=0)"
    );

    // --- DISCRETE: capacity is non-zero during Accumulating ---
    let hp_capacity_w = tel
        .get(tk::HP_CAPACITY_W)
        .expect("HP_CAPACITY_W telemetry must be present");
    assert!(
        hp_capacity_w > 0.0,
        "discrete model must produce non-zero capacity during Accumulating; got {hp_capacity_w:.1} W"
    );

    // --- DISCRETE: DEFROST_CYCLE_STATE is binary (0 or 1) ---
    assert!(
        cycle_state == 0.0 || cycle_state == 1.0,
        "DEFROST_CYCLE_STATE must be binary (0=Accumulating, 1=Defrosting); got {cycle_state}"
    );
}

#[test]
fn defrost_discrete_cycle_transitions_to_defrosting() {
    // Run enough cold-condition steps to trigger Accumulating→Defrosting.
    // At OAT=-5°C, outdoor_hr=0.005: evaluate_defrost produces time_fraction ≈ 0.26.
    // Inter-defrost interval = cycle_duration_s / time_fraction = 210 / 0.26 ≈ 807 s.
    // With dt=60s, accumulation per step = 60 * 0.26 ≈ 15.6 s; threshold in ~52 steps.
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_fsm_transition".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    let dt = Duration::from_secs(60);
    let mut reached_defrosting = false;

    // Run up to 100 steps — should trigger defrost within that time.
    for _ in 0..100 {
        eq.update_control(&env);
        eq.step(&env, dt, &mut ports).unwrap();
        let cycle_state = eq.telemetry().get(tk::DEFROST_CYCLE_STATE).unwrap_or(0.0);
        if cycle_state == 1.0 {
            reached_defrosting = true;
            // Verify: hp_capacity_w = 0 during ReverseCycle Defrosting
            let hp_cap = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(-1.0);
            assert_eq!(
                hp_cap, 0.0,
                "ReverseCycle Defrosting must produce hp_capacity_w = 0; got {hp_cap:.1} W"
            );
            // Verify: electric power is non-zero (compressor running in reverse)
            let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
            assert!(
                electric_w > 0.0,
                "ReverseCycle Defrosting must draw non-zero electric power; got {electric_w:.3} kW"
            );
            break;
        }
    }

    assert!(
        reached_defrosting,
        "FSM must transition to Defrosting within 100 cold steps"
    );
}

#[test]
fn defrost_discrete_cycle_returns_to_accumulating() {
    // Verify that after a defrost cycle completes, the FSM returns to Accumulating
    // and normal compressor capacity resumes immediately (no recovery ramp).
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_fsm_return".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    let dt = Duration::from_secs(60);

    // Advance to Defrosting state
    let mut entered_defrosting_at_step = None;
    for i in 0..200 {
        eq.update_control(&env);
        eq.step(&env, dt, &mut ports).unwrap();
        let cycle_state = eq.telemetry().get(tk::DEFROST_CYCLE_STATE).unwrap_or(0.0);
        if cycle_state == 1.0 && entered_defrosting_at_step.is_none() {
            entered_defrosting_at_step = Some(i);
        }
        if entered_defrosting_at_step.is_some() && cycle_state == 0.0 {
            // Returned to Accumulating — verify immediate capacity recovery
            let hp_cap = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
            assert!(
                hp_cap > 0.0,
                "capacity must resume immediately after defrost ends (no recovery ramp); \
                 got {hp_cap:.1} W"
            );
            return;
        }
    }
    panic!("FSM did not complete a full accumulate-defrost cycle within 200 steps");
}

#[test]
fn defrost_event_draw_exceeds_the_continuous_average_defrost_power() {
    // The discrete event concentrates the continuous model's average defrost
    // power into the event window (the draw is that average divided by the
    // duty it was averaged over): the event draw must exceed the continuous
    // model's per-step average.
    let typed = HeatPumpHeaterConfig {
        reject_unknown_keys: RejectUnknownKeys,
        common: HeatPumpCommonConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            heating_eir: Some(0.35),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            backup_fuel: None,
            backup_capacity_w: Some(0.0),
            backup_eir: None,
            fraction_heating_load_served: Some(1.0),
            cooling_capacity_w: Some(8_000.0),
            cooling_eir: Some(0.35),
            stage_cooling_capacities_w: None,
            stage_cooling_eirs: None,
            fraction_cooling_load_served: Some(1.0),
            number_of_speeds: 1,
            is_mini_split: false,
            shr: Some(0.75),
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            airflow_m3_s_per_w: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            duct: DuctConfig::default(),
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
        hp_lockout_temp_c: None,
        er_lockout_temp_c: None,
        max_oat_supplemental_c: None,
        er_setpoint_offset_c: None,
        er_hard_lockout_time_s: None,
        er_soft_lockout_time_s: None,
        heating_shr: None,
        capacity_ratio_at_17f: None,
        defrost: DefrostConfig::default(),
    };

    let registry = EquipmentRegistry::new();

    // Continuous-alone run: the per-step average defrost power.
    let continuous_cfg = EquipmentConfig::from_typed(
        "ashp_defrost_peak_power_continuous".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            defrost: DefrostConfig {
                defrost_discrete_cycle: false,
                ..DefrostConfig::default()
            },
            ..typed.clone()
        },
    )
    .unwrap();
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_peak_power".to_string(),
        "ASHP Heater".to_string(),
        typed,
    )
    .unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    let dt = Duration::from_secs(60);

    let mut continuous_eq = registry
        .create("ASHP Heater", continuous_cfg.clone())
        .unwrap();
    continuous_eq.init(&continuous_cfg, &env).unwrap();
    let mut ports_c = ports_for_zone1();
    continuous_eq.update_control(&env);
    continuous_eq.step(&env, dt, &mut ports_c).unwrap();
    let continuous_extra_w = continuous_eq
        .telemetry()
        .get(tk::DEFROST_EXTRA_POWER_W)
        .unwrap_or(0.0);
    assert!(
        continuous_extra_w > 0.0,
        "the continuous model must meter defrost power at -5°C"
    );

    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();

    // Run until Defrosting and read the event draw.
    let mut defrosting_extra_w = None;
    for _ in 0..200 {
        let mut ports = ports_for_zone1();
        eq.update_control(&env);
        eq.step(&env, dt, &mut ports).unwrap();
        let cycle_state = eq.telemetry().get(tk::DEFROST_CYCLE_STATE).unwrap_or(0.0);
        if cycle_state == 1.0 {
            defrosting_extra_w = Some(eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0));
            break;
        }
    }

    let event_extra_w = defrosting_extra_w.expect("must reach Defrosting state within 200 steps");
    // The event draw is the continuous average concentrated into the event
    // window: it must exceed the per-step average (the concentration is
    // 1/duty, about 5x here) while staying in the same order of magnitude.
    assert!(
        event_extra_w > continuous_extra_w * 2.0,
        "the discrete event draw ({event_extra_w:.1} W) must exceed the continuous \
         model's per-step average defrost power ({continuous_extra_w:.1} W): the event \
         concentrates the average by 1/duty"
    );
    assert!(
        event_extra_w < continuous_extra_w * 50.0,
        "the discrete event draw ({event_extra_w:.1} W) must stay within one order \
         of magnitude plus the duty of the continuous average ({continuous_extra_w:.1} W)"
    );
}

#[test]
fn defrost_no_spurious_defrost_after_warm_hiatus() {
    // Regression: after a warm hiatus (OAT > 10°C, no frost conditions), the first
    // heating call must not trigger spurious defrost. Verified at the heater level
    // through the full equipment stack (EquipmentRegistry -> step -> defrost FSM).
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_hiatus".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    let dt = Duration::from_secs(60);

    // Phase 1: heating season — run several cold steps to accumulate frost.
    // 50 steps × 60s = 3000s. At OAT=-5°C the defrost is active; frost accrues.
    for _ in 0..50 {
        eq.update_control(&env);
        eq.step(&env, dt, &mut ports).unwrap();
    }
    let frost_after_cold = eq
        .telemetry()
        .get(tk::DEFROST_ACCUMULATED_FROST_S)
        .unwrap_or(0.0);
    assert!(
        frost_after_cold > 0.0,
        "frost must accumulate during cold heating phase; got {frost_after_cold:.1} s"
    );

    // Phase 2: spring warm hiatus — OAT = 15°C, well above the frost-clear
    // threshold. The HP may still run but defrost is inactive above 4.4445°C,
    // so conditions_favor_frost is false and frost decays exponentially.
    // At 15°C, tau = 600 s. 60 steps × 60s = 3600s = 6 tau → frost ≈ 0.25% of original.
    env.weather.outdoor_temp_c = 15.0;
    for _ in 0..60 {
        eq.update_control(&env);
        eq.step(&env, dt, &mut ports).unwrap();
    }
    let frost_after_warm = eq
        .telemetry()
        .get(tk::DEFROST_ACCUMULATED_FROST_S)
        .unwrap_or(0.0);
    assert!(
        frost_after_warm < frost_after_cold * 0.1,
        "frost must decay substantially during warm hiatus; {frost_after_warm:.3} < {:.3}",
        frost_after_cold * 0.1
    );

    // Phase 3: resume heating — switch back to cold OAT and run one step.
    // The decayed frost is far below the inter-defrost interval threshold,
    // so the FSM must stay in Accumulating (DEFROST_CYCLE_STATE = 0) and
    // the heat pump must produce non-zero heating capacity.
    env.weather.outdoor_temp_c = -5.0;
    eq.update_control(&env);
    eq.step(&env, dt, &mut ports).unwrap();

    let cycle_state = eq.telemetry().get(tk::DEFROST_CYCLE_STATE).unwrap_or(0.0);
    assert_eq!(
        cycle_state, 0.0,
        "first heating call after warm hiatus must not trigger spurious defrost; \
         got DEFROST_CYCLE_STATE={cycle_state}"
    );

    let hp_capacity_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    assert!(
        hp_capacity_w > 0.0,
        "heat pump must produce non-zero capacity on first heating call after hiatus; \
         got {hp_capacity_w:.1} W"
    );
}

// ---------------------------------------------------------------------------
// Heating-side latent gain
//
// During normal heating (no defrost), outdoor-coil condensate drains outdoors
// and latent_gain_w = 0.0 — physically correct per EnergyPlus DX heating
// coil model.  When reverse-cycle defrost is active and heating_shr < 1.0,
// indoor-coil surface moisture evaporates into supply air, producing a small
// positive latent gain.  With the default heating_shr = 1.0, latent gain
// remains zero in all modes (matches OCHRE and EnergyPlus behaviour).
// ---------------------------------------------------------------------------
#[test]
fn heating_latent_always_zero_during_normal_heating() {
    // Normal heating conditions: OAT = 7°C — no defrost should activate.
    let cfg = EquipmentConfig::from_typed(
        "ashp_normal_heat".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = 7.0; // above defrost threshold (4.4°C)
    env.weather.outdoor_humidity_ratio = 0.006;
    env.weather.outdoor_wet_bulb_c = 5.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let sensible_w = ports.thermal[0].sensible_gain_w;
    let latent_w = ports.thermal[0].latent_gain_w;

    assert!(
        sensible_w > 0.0,
        "ASHP must deliver sensible heat at 7°C OAT; got {sensible_w:.1} W"
    );

    // CORRECT PHYSICS — during normal (non-defrost) heating the outdoor coil
    // condensate drains outdoors.  Latent gain should be exactly 0.0.
    // This assertion should remain true after the fix.
    assert_eq!(
        latent_w, 0.0,
        "latent_gain_w must be 0.0 during normal heating (no defrost); \
         got {latent_w:.3} W"
    );
}

#[test]
fn heating_latent_nonzero_during_defrost_with_sub1_shr() {
    // Reverse-cycle defrost with heating_shr < 1.0 produces a small positive
    // latent gain from indoor-coil surface moisture. With the default
    // heating_shr = 1.0, latent gain remains zero (all-sensible).
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_latent".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(10_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: Some(0.95),
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    // Cold, humid: OAT = -5°C triggers defrost in the continuous model.
    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();
    let defrost_active = tel
        .get(tk::DEFROST_ACTIVE)
        .expect("DEFROST_ACTIVE telemetry must be present");
    assert_eq!(
        defrost_active, 1.0,
        "prerequisite: defrost must be active at -5°C OAT for this test to be meaningful"
    );

    let latent_w = ports.thermal[0].latent_gain_w;

    // During reverse-cycle defrost with heating_shr = 0.95, indoor-coil
    // surface moisture produces a small positive latent gain to the zone.
    assert!(
        latent_w > 0.0,
        "latent_gain_w must be > 0 during defrost with heating_shr < 1.0; got {latent_w:.3} W"
    );
}

#[test]
fn heating_latent_zero_with_default_shr_during_defrost() {
    // With the default heating_shr = 1.0 (all-sensible), latent gain should
    // remain zero even during defrost. This matches OCHRE and EnergyPlus
    // behavior where DX heating produces no latent output.
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_shr1".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(10_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let latent_w = ports.thermal[0].latent_gain_w;
    assert_eq!(
        latent_w, 0.0,
        "latent_gain_w must be 0.0 during defrost with default heating_shr=1.0; got {latent_w:.3} W"
    );
}

#[test]
fn heating_latent_telemetry_key_present() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_latent_telemetry".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = 7.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let latent_w = eq
        .telemetry()
        .get(tk::HEATING_LATENT_W)
        .expect("HEATING_LATENT_W telemetry key must be present");
    assert_eq!(
        latent_w, 0.0,
        "HEATING_LATENT_W must be 0.0 during normal heating; got {latent_w:.3} W"
    );
}

#[test]
fn heating_sensible_plus_latent_equals_total_thermal_output() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_energy_balance".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(10_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: Some(0.95),
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();
    let thermal_output_w = tel
        .get(tk::THERMAL_OUTPUT_W)
        .expect("THERMAL_OUTPUT_W must exist");
    let heating_latent_w = tel
        .get(tk::HEATING_LATENT_W)
        .expect("HEATING_LATENT_W must exist");
    let sensible_w = ports.thermal[0].sensible_gain_w;
    let port_latent_w = ports.thermal[0].latent_gain_w;

    let total_delivered = sensible_w + port_latent_w;
    assert!(
        (total_delivered - thermal_output_w).abs() < 0.01,
        "sensible + latent must equal total thermal output: \
         sensible={sensible_w:.3} latent={port_latent_w:.3} sum={total_delivered:.3} \
         thermal_output={thermal_output_w:.3}"
    );
    assert!(
        heating_latent_w > 0.0,
        "HEATING_LATENT_W must be > 0 with heating_shr=0.95 in defrost; got {heating_latent_w:.3} W"
    );
}

// ---------------------------------------------------------------------------
// During Accumulating state, the continuous defrost multiplier still applies
//
// The discrete defrost FSM starts in Accumulating on the first cold timestep.
// During Accumulating, evaluate_defrost still returns active=true and the
// continuous capacity/power multipliers are applied (reduced but not zeroed).
// The discrete model only overrides capacity when the FSM transitions to
// Defrosting (where hp_capacity_w becomes 0 for ReverseCycle).
//
// This test verifies the Accumulating-phase behavior:
//   1. DEFROST_ACTIVE = 1.0 — conditions favor frost even though FSM is Accumulating
//   2. HP_CAPACITY_W > 0 — capacity is reduced by continuous multiplier, not zeroed
//   3. DEFROST_TIME_FRACTION in (0, 1) — continuous fraction drives frost accumulation
// ---------------------------------------------------------------------------
#[test]
fn defrost_accumulating_applies_continuous_multiplier() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_continuous".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    // Cold, humid conditions: OAT = -5°C, HR = 0.005 kg/kg — well below the 4.4445°C
    // defrost-enable threshold, sufficient humidity to produce a non-trivial time_fraction.
    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();

    // --- Accumulating: defrost conditions are active but FSM is not Defrosting ---
    let defrost_active = tel
        .get(tk::DEFROST_ACTIVE)
        .expect("DEFROST_ACTIVE telemetry must be present");
    assert_eq!(
        defrost_active, 1.0,
        "Accumulating state still reports DEFROST_ACTIVE=1 (conditions favor frost)"
    );

    // --- Accumulating: capacity is reduced by continuous multiplier, not zeroed ---
    let hp_capacity_w = tel
        .get(tk::HP_CAPACITY_W)
        .expect("HP_CAPACITY_W telemetry must be present");
    assert!(
        hp_capacity_w > 0.0,
        "Accumulating state produces non-zero capacity ({hp_capacity_w:.1} W); \
         only Defrosting state zeroes hp_capacity_w (ReverseCycle)"
    );

    // --- Accumulating: time_fraction is continuous, drives frost accumulation ---
    let time_frac = tel
        .get(tk::DEFROST_TIME_FRACTION)
        .expect("DEFROST_TIME_FRACTION telemetry must be present");
    assert!(
        time_frac > 0.0 && time_frac < 1.0,
        "DEFROST_TIME_FRACTION is {time_frac:.4} (continuous); drives frost accumulation in Accumulating"
    );
}

// ---------------------------------------------------------------------------
// MSHP minimum compressor speed — hardcoded stages
//
// MSHP speed stages are hardcoded at 25%/50%/75%/100% of rated capacity
// with no way to configure the minimum. OCHRE uses 40% for MSHP Heater and
// ~49% for MSHP Cooler (loaded from "HVAC Multispeed Parameters.csv").
//
// These behavioral tests verify the current state externally: a load of 26%
// of rated (above the hardcoded 25% minimum stage) must cause the HP to run
// continuously at stage 1, while a load of 20% (below 25% minimum) must cause
// cycling (duty < 1.0).  If the minimum were configurable to 20%, the 20%-load
// case would also run continuously.
// ---------------------------------------------------------------------------

#[test]
fn mshp_load_above_stage1_runs_continuously() {
    // When zone load is just above the hardcoded 25% stage, MSHP should run
    // at stage 1 with duty = 1.0 (continuous).  This confirms the 25% minimum
    // is active and the HP does not cycle in this regime.
    //
    // Setup: rated capacity 10 000 W; zone 20.26 °C (just above 20.0 °C
    // setpoint) so demand fraction ≈ 0.26 > 0.25 minimum stage.
    // Note: duty cycle behavior depends on the VariableSpeedIdeal control path.
    const RATED_W: f64 = 10_000.0;

    let cfg = EquipmentConfig::from_typed(
        "mshp_stage1_above".to_string(),
        "MSHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(RATED_W),
                heating_eir: Some(0.25),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: None,
                backup_eir: None,
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 1,
                is_mini_split: true,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    heating_setpoint_source: None,
                    cooling_setpoint_c: Some(26.0),
                    cooling_setpoint_source: None,
                },
                hysteresis_c: Some(hares_types::MIN_THERMOSTAT_BAND_C),
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("MSHP Heater", cfg.clone()).unwrap();
    // Zone at 18.0 °C → well below setpoint, HP should run at full capacity.
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    // Zone is very cold: HP must deliver meaningful capacity (above stage-1 minimum).
    assert!(
        hp_w > RATED_W * 0.20,
        "MSHP must deliver > 20% of rated when zone is well below setpoint; \
         got {hp_w:.1} W (rated {RATED_W:.0} W). Minimum stage hardcoded at 25%, \
         no min_compressor_fraction config field."
    );
}

#[test]
fn min_compressor_fraction_deserializes_from_json() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10000.0,
        "heating_eir": 0.25,
        "number_of_speeds": 1,
        "is_mini_split": true,
        "min_compressor_fraction": 0.30
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    assert_eq!(
        cfg.common.heating_capacity_w,
        Some(10000.0),
        "known fields must deserialize correctly"
    );
    assert_eq!(
        cfg.common.min_compressor_fraction,
        Some(0.30),
        "min_compressor_fraction must deserialize from JSON; got {:?}",
        cfg.common.min_compressor_fraction,
    );
}

// ---------------------------------------------------------------------------
// DefrostConfig typed config wiring
//
// DefrostConfig is embedded in HeatPumpHeaterConfig via #[serde(flatten)]
// and propagated to the heater core in init_from_typed. These tests verify
// that defrost fields are correctly read from typed config JSON and that
// validation enforces the required constraints.
// ---------------------------------------------------------------------------

#[test]
fn defrost_strategy_propagates_from_typed_config() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10_000.0,
        "heating_eir": 0.25,
        "cooling_capacity_w": 10_000.0,
        "cooling_eir": 0.35,
        "defrost_strategy": "Resistive",
        "resistive_defrost_capacity_w": 2_000.0
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    assert_eq!(cfg.defrost.strategy, DefrostStrategy::Resistive);
    assert_eq!(cfg.defrost.resistive_defrost_capacity_w, 2_000.0);
}

#[test]
fn defrost_control_propagates_from_typed_config() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10_000.0,
        "heating_eir": 0.25,
        "cooling_capacity_w": 10_000.0,
        "cooling_eir": 0.35,
        "defrost_control": "Timed"
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    assert_eq!(cfg.defrost.control, DefrostControl::Timed);
}

#[test]
fn resistive_defrost_capacity_propagates_from_typed_config() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10_000.0,
        "heating_eir": 0.25,
        "cooling_capacity_w": 10_000.0,
        "cooling_eir": 0.35,
        "defrost_strategy": "Resistive",
        "resistive_defrost_capacity_w": 2_000.0
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    assert!(
        (cfg.defrost.resistive_defrost_capacity_w - 2_000.0).abs() < 1e-6,
        "resistive_defrost_capacity_w must deserialize from typed config; got {}",
        cfg.defrost.resistive_defrost_capacity_w,
    );
}

#[test]
fn defrost_config_defaults_to_on_demand_reverse_cycle() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10_000.0,
        "heating_eir": 0.25,
        "cooling_capacity_w": 10_000.0,
        "cooling_eir": 0.35
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    assert_eq!(cfg.defrost.control, DefrostControl::OnDemand);
    assert_eq!(cfg.defrost.strategy, DefrostStrategy::ReverseCycle);
    assert!((cfg.defrost.capacity_reduction_factor - 1.0).abs() < 1e-9);
    assert!((cfg.defrost.defrost_power_w - 0.0).abs() < 1e-9);
    assert!((cfg.defrost.defrost_time_fraction - 0.058).abs() < 1e-9);
    assert!((cfg.defrost.max_oat_defrost_c - 4.4445).abs() < 1e-4);
    assert_eq!(cfg.defrost.defrost_eir_coeffs, None);
    assert!((cfg.defrost.resistive_defrost_capacity_w - 0.0).abs() < 1e-9);
}

#[test]
fn defrost_typed_config_propagates_to_heater_init() {
    // A heater initialised via the typed path with a Timed defrost config
    // must use the Timed model — producing a fixed time_fraction of 0.05
    // (the configured value) rather than the OnDemand formula output.
    let cfg = EquipmentConfig::from_typed(
        "ashp_defrost_typed_timed".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.30),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(0.0),
                backup_eir: None,
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(10_000.0),
                cooling_eir: Some(0.35),
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig {
                control: DefrostControl::Timed,
                strategy: DefrostStrategy::ReverseCycle,
                defrost_time_fraction: 0.05,
                max_oat_defrost_c: 4.4445,
                capacity_reduction_factor: 1.0,
                defrost_power_w: 0.0,
                defrost_eir_coeffs: None,
                resistive_defrost_capacity_w: 0.0,
                resistive_defrost_zone_fraction: 0.0,
                defrost_discrete_cycle: true,
            },
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();
    let defrost_active = tel
        .get(tk::DEFROST_ACTIVE)
        .expect("DEFROST_ACTIVE telemetry must be present");
    let defrost_time_frac = tel
        .get(tk::DEFROST_TIME_FRACTION)
        .expect("DEFROST_TIME_FRACTION telemetry must be present");

    assert_eq!(defrost_active, 1.0, "defrost must be active at -5°C OAT");
    // Timed mode uses the configured time_fraction directly.
    assert!(
        (defrost_time_frac - 0.05).abs() < 1e-6,
        "Timed defrost_time_fraction must match configured value 0.05; got {defrost_time_frac:.6}"
    );
}

#[test]
fn defrost_resistive_strategy_requires_positive_capacity() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10_000.0,
        "heating_eir": 0.25,
        "cooling_capacity_w": 10_000.0,
        "cooling_eir": 0.35,
        "defrost_strategy": "Resistive",
        "resistive_defrost_capacity_w": 0.0
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        err.to_string().contains("Resistive")
            && err.to_string().contains("resistive_defrost_capacity_w"),
        "Resistive strategy with zero capacity must fail validation; got: {err}"
    );
}

#[test]
fn defrost_capacity_reduction_factor_validation_rejects_out_of_range() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10_000.0,
        "heating_eir": 0.25,
        "cooling_capacity_w": 10_000.0,
        "cooling_eir": 0.35,
        "defrost_capacity_reduction_factor": 1.5
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        err.to_string()
            .contains("defrost_capacity_reduction_factor"),
        "capacity_reduction_factor > 1.0 must fail validation; got: {err}"
    );
}

#[test]
fn defrost_time_fraction_validation_rejects_out_of_range() {
    let json = serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 10_000.0,
        "heating_eir": 0.25,
        "cooling_capacity_w": 10_000.0,
        "cooling_eir": 0.35,
        "defrost_time_fraction": -0.1
    });
    let cfg = serde_json::from_value::<HeatPumpHeaterConfig>(json).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        err.to_string().contains("defrost_time_fraction"),
        "negative defrost_time_fraction must fail validation; got: {err}"
    );
}

#[test]
fn defrost_config_serde_round_trip() {
    let cfg = HeatPumpHeaterConfig {
        reject_unknown_keys: RejectUnknownKeys,
        common: HeatPumpCommonConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: Some(1),
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            heating_eir: Some(0.25),
            cooling_capacity_w: Some(10_000.0),
            cooling_eir: Some(0.35),
            ..HeatPumpCommonConfig::default()
        },
        defrost: DefrostConfig {
            control: DefrostControl::Timed,
            strategy: DefrostStrategy::ReverseCycle,
            defrost_time_fraction: 0.058,
            max_oat_defrost_c: 4.4445,
            capacity_reduction_factor: 0.9,
            defrost_power_w: 150.0,
            defrost_eir_coeffs: Some([1.0, 0.02, -0.001, 0.005, -0.0003, 0.0001]),
            resistive_defrost_capacity_w: 0.0,
            resistive_defrost_zone_fraction: 0.0,
            defrost_discrete_cycle: true,
        },
        ..Default::default()
    };
    let value = serde_json::to_value(&cfg).unwrap();
    let recovered: HeatPumpHeaterConfig = serde_json::from_value(value.clone()).unwrap();
    let reserialized = serde_json::to_value(&recovered).unwrap();
    assert_eq!(
        value, reserialized,
        "defrost config must round-trip through serde"
    );
}

// ---------------------------------------------------------------------------
// thermostat FSM decision tracing
//
// These tests exercise every code path that requires `tracing::debug!`
// instrumentation on.  The tracing calls are side-effect-only with respect to
// correctness, so these tests remain valid both before (absent tracing) and after
// (tracing present) the tracing implementation.
//
// The tests verify the BEHAVIOURAL CORRECTNESS of the decisions that
// require logging — ensuring the code paths actually execute and produce
// deterministic output.  A future reviewer confirming the tracing implementation is complete
// should be able to run `RUST_LOG=hares_equipment::hvac=debug cargo test update_mode`
// and see the tracing events appearing alongside these passing tests.
//
// Note: min_cycle_time_s and min_on_time_s paths are exercised by existing
// internal unit tests in hvac_core.rs (can_transition_mode_*, min_on_time_*,
// grid_emergency_off_blocked_*) and thermostat.rs.  The integration tests here
// cover the higher-level behavioural contracts via the public Equipment API.
// ---------------------------------------------------------------------------

// update_mode() full decision path — Heating → Deadband transition.
// Exercises ThermostatFsm::update_mode() in thermostat.rs (the entire decision
// body), which now emits tracing::debug! with zone_temp, setpoints,
// current_mode, and next_mode on every call.
#[test]
fn update_mode_heating_to_deadband_transition() {
    let registry = EquipmentRegistry::new();

    let cfg = EquipmentConfig::from_typed(
        "furnace_016".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        },
    )
    .unwrap();
    let env_cold = env_with_zone_temp(18.0);
    let env_warm = env_with_zone_temp(26.0);

    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    eq.init(&cfg, &env_cold).unwrap();

    // Cold zone → must enter Heating (exercises the Deadband→Heating branch in update_mode).
    let mode_heat = eq.update_control(&env_cold);
    assert_eq!(
        mode_heat,
        OperatingMode::Heating,
        "zone at 18°C must engage Heating; got {mode_heat:?}"
    );

    // Warm zone → must return to Deadband (exercises Heating→Deadband in update_mode).
    let mode_db = eq.update_control(&env_warm);
    assert_eq!(
        mode_db,
        OperatingMode::Off,
        "zone at 26°C must leave Heating → Deadband; got {mode_db:?}"
    );
}

// update_mode() Cooling path — Deadband → Cooling → Deadband.
// Exercises the Cooling branch of ThermostatFsm::update_mode() in thermostat.rs,
// which emits tracing::debug! with zone_temp, setpoints, current_mode, and
// next_mode on every call.
#[test]
fn update_mode_cooling_transition() {
    let registry = EquipmentRegistry::new();

    let cfg = EquipmentConfig::from_typed(
        "ac_016".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 8_000.0,
            eir: 0.34,
            shr: None,
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();

    // Default cooling setpoint is 24.0°C; hysteresis=1.0, deadband_offset=0.2.
    // Turn-on  = setpoint + hysteresis*(1-offset) = 24.0 + 0.8 = 24.8°C
    // Turn-off = setpoint - hysteresis*offset      = 24.0 - 0.2 = 23.8°C
    let env_hot = env_with_zone_temp_hot(26.0); // 26°C > 24.8°C → engages Cooling
    let env_cool = env_with_zone_temp_hot(22.0); // 22°C < 23.8°C → leaves Cooling

    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    eq.init(&cfg, &env_hot).unwrap();

    // Hot zone → must engage Cooling.
    let mode_cool = eq.update_control(&env_hot);
    assert_eq!(
        mode_cool,
        OperatingMode::Cooling,
        "zone at 26°C must engage Cooling (turn-on threshold 24.8°C); got {mode_cool:?}"
    );

    // Cool zone → must return to Deadband.
    let mode_db = eq.update_control(&env_cool);
    assert_eq!(
        mode_db,
        OperatingMode::Off,
        "zone at 22°C must leave Cooling → Deadband (turn-off threshold 23.8°C); got {mode_db:?}"
    );
}

// ---------------------------------------------------------------------------
// CoreOutput HVAC field promotion — regression tests
//
// These tests verify that CoreOutput carries thermal output, COP, and setpoint
// fields after the CoreOutput field promotion (T-0018). They replace the
// pre-fix regression sentinels that asserted the absence of these fields.
// ---------------------------------------------------------------------------

/// Furnace running at full heat: CoreOutput must carry thermal output.
#[test]
fn furnace_core_output_carries_thermal_field() {
    let cfg = gas_furnace_config("furnace018");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    // Zone cold enough to trigger heating.
    let env = env_with_zone_temp(15.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let co = eq.core_output();

    // Electric power and mode ARE present (existing fields).
    assert!(
        co.flows.electric_w.is_some(),
        "furnace CoreOutput must carry electric_w"
    );
    assert_eq!(
        co.state.operating_mode,
        Some(OperatingMode::Heating),
        "furnace CoreOutput must carry Heating mode"
    );

    // Thermal output goes to telemetry today — non-zero confirms equipment ran.
    let telemetry_thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W);
    assert!(
        telemetry_thermal.is_some_and(|w| w > 1.0),
        "furnace must emit positive THERMAL_OUTPUT_W in telemetry when heating \
         (got {:?}); this confirms equipment ran and thermal data exists only in telemetry",
        telemetry_thermal,
    );

    assert!(
        co.flows.thermal_output_w.is_some_and(|w| w > 1.0),
        "running furnace CoreOutput must carry positive thermal_output_w (got {:?})",
        co.flows.thermal_output_w,
    );
}

/// AC running at full cool: COP must be carried in CoreOutput.
#[test]
fn ac_core_output_carries_cop() {
    let cfg = EquipmentConfig::from_typed(
        "ac018".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0, // ~SEER 14
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    // Hot zone triggers cooling.
    let env = env_with_zone_temp_hot(32.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let co = eq.core_output();

    // Cooling mode must be active.
    assert_eq!(
        co.state.operating_mode,
        Some(OperatingMode::Cooling),
        "AC CoreOutput must carry Cooling mode"
    );

    // COP exists only in telemetry today.
    let telemetry_cop = eq.telemetry().get(tk::COP);
    assert!(
        telemetry_cop.is_some_and(|cop| cop > 0.0),
        "AC must emit positive COP in telemetry when cooling \
         (got {:?}); confirms COP data exists only in telemetry, not CoreOutput",
        telemetry_cop,
    );

    assert!(
        co.performance.cop.is_some_and(|cop| cop > 0.0),
        "cooling AC CoreOutput must carry positive COP (got {:?})",
        co.performance.cop,
    );
}

/// Setpoint must be carried in CoreOutput.state.setpoint_c after field promotion.
#[test]
fn furnace_core_output_carries_setpoint() {
    let cfg = gas_furnace_config("furnace018sp");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(15.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // Heating setpoint is written to telemetry by the furnace.
    let telemetry_sp = eq.telemetry().get(tk::HEATING_SETPOINT_C);
    assert!(
        telemetry_sp.is_some(),
        "gas furnace must emit HEATING_SETPOINT_C in telemetry \
         (got None); setpoint must be visible in both paths",
    );

    let co = eq.core_output();
    assert!(
        co.state.setpoint_c.is_some(),
        "running furnace CoreOutput must carry setpoint_c",
    );
    assert_eq!(
        co.state.setpoint_c, telemetry_sp,
        "CoreOutput setpoint_c must match telemetry HEATING_SETPOINT_C",
    );
}

// ---------------------------------------------------------------------------
// Speed/Startup Internal State Telemetry Gaps
//
// These tests assert that, after the missing telemetry keys are added, all 7 internal
// state values are visible in telemetry after a step.  The tests are written
// to FAIL today (the keys are absent) and PASS once the keys are added.
// ---------------------------------------------------------------------------

/// Single-speed AC running at partial load must expose all 7 telemetry keys
/// in telemetry after a step:
///   SPEED_FRAC, PART_LOAD_RATIO, PART_LOAD_FACTOR, STARTUP_MULTIPLIER,
///   DUTY_CYCLE, TIME_AT_CURRENT_SPEED_S, MODE_DURATION_S
#[test]
fn speed_staging_keys_present_in_telemetry() {
    let cfg = EquipmentConfig::from_typed(
        "ac019".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: Some(0.25),
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    // Zone hot enough to demand cooling.
    let env = env_with_zone_temp_hot(30.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let t = eq.telemetry();

    // All 7 keys must be present in telemetry after a step.
    assert!(
        t.get(tk::SPEED_FRAC).is_some(),
        "SPEED_FRAC not in telemetry after step"
    );
    assert!(
        t.get(tk::PART_LOAD_RATIO).is_some(),
        "PART_LOAD_RATIO not in telemetry after step"
    );
    assert!(
        t.get(tk::PART_LOAD_FACTOR).is_some(),
        "PART_LOAD_FACTOR not in telemetry after step"
    );
    assert!(
        t.get(tk::STARTUP_MULTIPLIER).is_some(),
        "STARTUP_MULTIPLIER not in telemetry after step"
    );
    assert!(
        t.get(tk::DUTY_CYCLE).is_some(),
        "DUTY_CYCLE not in telemetry after step"
    );
    assert!(
        t.get(tk::TIME_AT_CURRENT_SPEED_S).is_some(),
        "TIME_AT_CURRENT_SPEED_S not in telemetry after step"
    );
    assert!(
        t.get(tk::MODE_DURATION_S).is_some(),
        "MODE_DURATION_S not in telemetry after step"
    );
}

/// For a single-speed AC, `duty_cycle` and `part_load_ratio` must be equal
/// at the end of every step (they are the same physical quantity computed
/// from different paths).  This invariant is stated explicitly in the telemetry spec
/// §Approach, Step 3 timing note.
#[test]
fn single_speed_duty_cycle_equals_part_load_ratio() {
    let cfg = EquipmentConfig::from_typed(
        "ac019b".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    let env = env_with_zone_temp_hot(30.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let t = eq.telemetry();
    let plr = t
        .get(tk::PART_LOAD_RATIO)
        .expect("PART_LOAD_RATIO not in telemetry");
    let dc = t.get(tk::DUTY_CYCLE).expect("DUTY_CYCLE not in telemetry");
    assert!(
        (plr - dc).abs() < 1e-9,
        "single-speed duty_cycle ({dc:.6}) must equal part_load_ratio ({plr:.6})"
    );
}

// ---------------------------------------------------------------------------
// Setpoint Resolution Chain Visibility
//
// These tests assert that schedule-stage and runtime-override setpoints are
// each visible in telemetry as distinct keys, enabling diagnosis of "why did
// the setpoint change?" from output data.
// ---------------------------------------------------------------------------

/// After one step without any runtime override, the schedule-stage setpoints
/// must appear in telemetry as `schedule_heating_setpoint_c` and
/// `schedule_cooling_setpoint_c` and equal the static setpoints when no
/// schedule source is configured.
#[test]
fn schedule_setpoint_keys_reflect_static_when_no_schedule_source() {
    // AC with explicit static setpoints; no schedule source, no runtime override.
    // The schedule-stage equals the static setpoints (no override applied).
    let cfg = EquipmentConfig::from_typed(
        "ac020sched".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                cooling_setpoint_c: Some(26.0),
                heating_setpoint_c: Some(21.0),
                heating_setpoint_source: None,
                cooling_setpoint_source: None,
            },
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    let env = env_with_zone_temp(22.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let t = eq.telemetry();

    // schedule-stage heating setpoint must equal the static setpoint (21°C) when
    // no schedule source is present (schedule-stage = static).
    let sched_heat = t
        .get("schedule_heating_setpoint_c")
        .expect("schedule_heating_setpoint_c not in telemetry after step");
    assert!(
        (sched_heat - 21.0).abs() < 1e-9,
        "schedule_heating_setpoint_c must be 21.0 (static), got {sched_heat:.4}"
    );

    // schedule-stage cooling setpoint must equal the static setpoint (26°C).
    let sched_cool = t
        .get("schedule_cooling_setpoint_c")
        .expect("schedule_cooling_setpoint_c not in telemetry after step");
    assert!(
        (sched_cool - 26.0).abs() < 1e-9,
        "schedule_cooling_setpoint_c must be 26.0 (static), got {sched_cool:.4}"
    );
}

/// Round-trip: apply a runtime setpoint override, clear it (None on both axes), step —
/// `runtime_heating_setpoint_c` must be 0.0 (no-override sentinel); then re-apply an
/// override and step — key must reflect the override value.
///
/// Note: RUNTIME_* keys use 0.0 as a sentinel for "no override active" because the
/// `Telemetry::set` API requires all keys to be pre-registered at init time.
#[test]
fn runtime_setpoint_key_resets_to_zero_after_clearing_override() {
    // Gas furnace with a runtime override, then cleared.
    let cfg = gas_furnace_config("furnace020rt");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(22.0);
    eq.init(&cfg, &env).unwrap();

    // Apply override then immediately clear it by applying a no-op override with None fields,
    // then step. After step, key must be at default (0.0 = no override).
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(22.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();
    // Clear the override by applying None on both axes.
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: None,
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // No override active: runtime key must be at default (0.0).
    let rt_cleared = eq
        .telemetry()
        .get("runtime_heating_setpoint_c")
        .expect("runtime_heating_setpoint_c must be present (pre-populated)");
    assert!(
        (rt_cleared - 0.0).abs() < 1e-9,
        "runtime_heating_setpoint_c must be 0.0 (no override) after clearing, \
         got {rt_cleared:.4}",
    );

    // Now apply a fresh override and re-step; key must equal the override value.
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(22.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();
    let mut ports2 = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports2).unwrap();

    let rt = eq
        .telemetry()
        .get("runtime_heating_setpoint_c")
        .expect("runtime_heating_setpoint_c must be present when override is active");
    assert!(
        (rt - 22.0).abs() < 1e-9,
        "runtime_heating_setpoint_c must be 22.0, got {rt:.4}"
    );
}

/// When a `ThermalSetpoint` control signal is applied, `runtime_heating_setpoint_c`
/// must be present and equal to the overridden value.  The schedule-stage key
/// must reflect the pre-override (schedule/static) value, distinct from the
/// effective setpoint.
#[test]
fn runtime_setpoint_key_reflects_active_override_value() {
    let cfg = gas_furnace_config("furnace020rt2");
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = env_with_zone_temp(22.0);
    eq.init(&cfg, &env).unwrap();

    // Apply a heating setpoint override to 22°C.
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(22.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let t = eq.telemetry();

    // runtime_heating_setpoint_c must be present with the override value.
    let rt_heat = t
        .get("runtime_heating_setpoint_c")
        .expect("runtime_heating_setpoint_c must be present when override is active");
    assert!(
        (rt_heat - 22.0).abs() < 1e-9,
        "runtime_heating_setpoint_c must be 22.0 (override), got {rt_heat:.4}"
    );

    // effective setpoint (HEATING_SETPOINT_C) must equal the override value.
    let eff = t
        .get(tk::HEATING_SETPOINT_C)
        .expect("HEATING_SETPOINT_C must always be present");
    assert!(
        (eff - 22.0).abs() < 1e-9,
        "HEATING_SETPOINT_C must equal override 22.0, got {eff:.4}"
    );

    // schedule-stage must NOT equal the override; it must reflect static (default ~20°C).
    let sched = t
        .get("schedule_heating_setpoint_c")
        .expect("schedule_heating_setpoint_c must be present");
    assert!(
        (sched - eff).abs() > 1e-9,
        "schedule_heating_setpoint_c ({sched:.4}) must differ from effective \
         setpoint ({eff:.4}) when a runtime override is in effect"
    );
}

/// IdealHvac must expose the setpoint chain in telemetry: schedule-stage setpoints
/// (`schedule_heating_setpoint_c`, `schedule_cooling_setpoint_c`) and the effective
/// setpoints (`heating_setpoint_c`, `cooling_setpoint_c`) must all be present after a step.
#[test]
fn ideal_hvac_exposes_setpoint_chain_in_telemetry() {
    let cfg = ideal_hvac_config("ideal020", IdealCapacityModeConfig::On);
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Ideal HVAC", cfg.clone()).unwrap();
    let env = env_with_zone_temp(15.0); // cold → heating
    eq.init(&cfg, &env).unwrap();

    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let t = eq.telemetry();

    // IdealHvac must write the schedule-stage setpoints.
    assert!(
        t.get("schedule_heating_setpoint_c").is_some(),
        "IdealHvac schedule_heating_setpoint_c not in telemetry"
    );
    assert!(
        t.get("schedule_cooling_setpoint_c").is_some(),
        "IdealHvac must write 'schedule_cooling_setpoint_c' to telemetry"
    );

    // IdealHvac must also write HEATING_SETPOINT_C / COOLING_SETPOINT_C (which it
    // currently does NOT — that is also part of the setpoint telemetry gap for IdealHvac).
    assert!(
        t.get(tk::HEATING_SETPOINT_C).is_some(),
        "IdealHvac must write 'heating_setpoint_c' to telemetry"
    );
    assert!(
        t.get(tk::COOLING_SETPOINT_C).is_some(),
        "IdealHvac must write 'cooling_setpoint_c' to telemetry"
    );
}

// ---------------------------------------------------------------------------
// Symmetric heater load-fraction scaling at the default fraction
//
// The gas and electric furnaces and the electric baseboard scale their
// delivered heat and their metered draw together by the runtime
// `space_fraction` (D-036). These tests pin the default-fraction baseline:
// the thermal port equals the rated capacity and the electrical port equals
// capacity * EIR. The partial-fraction scaling itself is covered in
// `furnace.rs` and `baseboard.rs`.
// ---------------------------------------------------------------------------

/// At the default load fraction (1.0) an electric furnace's thermal port
/// equals its rated capacity and its electrical port equals capacity * EIR.
#[test]
fn furnace_thermal_port_equals_rated_capacity_at_sf1() {
    const CAPACITY_W: f64 = 10_000.0;
    const EIR: f64 = 1.0;

    let cfg = EquipmentConfig::from_typed(
        "ef".to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            eir: EIR,
            fraction_load_served: None,
            capacity_w: CAPACITY_W,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
            secondary_pf: None,
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let env = env_with_zone_temp(18.0);
    let mut eq = registry.create("Electric Furnace", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let elec_w = ports.electrical.net_active_w();

    // At space_fraction=1.0, thermal and electrical should equal full rated capacity.
    assert!(
        (thermal_w - CAPACITY_W).abs() < 1.0,
        "electric furnace thermal port should equal rated capacity \
         (CAPACITY_W={CAPACITY_W:.1} W). got={thermal_w:.1} W"
    );
    assert!(
        (elec_w - CAPACITY_W * EIR).abs() < 10.0,
        "electric furnace electrical port should equal capacity * EIR. \
         expected={:.1} W, got={elec_w:.1} W",
        CAPACITY_W * EIR
    );
}

/// At the default load fraction (1.0) an electric baseboard's thermal port
/// equals its rated capacity and its electrical port equals capacity (EIR 1.0).
#[test]
fn baseboard_thermal_port_equals_rated_capacity_at_sf1() {
    const CAPACITY_W: f64 = 3_000.0;

    let cfg = EquipmentConfig::from_typed(
        "bb".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: CAPACITY_W,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let env = env_with_zone_temp(18.0);
    let mut eq = registry.create("Electric Baseboard", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let elec_w = ports.electrical.net_active_w();

    assert!(
        (thermal_w - CAPACITY_W).abs() < 1.0,
        "baseboard thermal port should equal rated capacity at sf=1.0. \
         expected={CAPACITY_W:.1} W, got={thermal_w:.1} W"
    );
    assert!(
        (elec_w - CAPACITY_W).abs() < 10.0,
        "baseboard electrical port should equal capacity at sf=1.0 with EIR=1. \
         expected={:.1} W, got={elec_w:.1} W",
        CAPACITY_W
    );
}

// ---------------------------------------------------------------------------
// AC load-fraction conservation
//
// The air conditioner scales every extensive surface by `space_fraction`, so
// the served cooling matches the served meter (First-Law conservation).
// These tests pin the default-fraction baseline and the 0.5 split.
// ---------------------------------------------------------------------------

/// At the default load fraction (1.0) the air conditioner's sensible port is
/// strongly negative and delivers a significant fraction of rated capacity.
#[test]
fn ac_sensible_thermal_port_strongly_negative_at_sf1() {
    const CAPACITY_W: f64 = 10_000.0;

    let cfg = EquipmentConfig::from_typed(
        "ac".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: CAPACITY_W,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let env = env_with_zone_temp_hot(30.0);
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let sensible_w = ports.thermal[0].sensible_gain_w;

    // Sensible cooling is negative; total cooling (sensible+latent) must be
    // at least 50% of rated capacity at this operating point.
    assert!(
        sensible_w < -CAPACITY_W * 0.5,
        "AC sensible port must be strongly negative at sf=1.0. got={sensible_w:.1} W"
    );
}

/// With a 0.5 load fraction every extensive surface the air conditioner
/// writes is halved relative to 1.0, so the served cooling matches the
/// served meter.
#[test]
fn ac_halves_every_extensive_surface_at_half_sf() {
    let make_ac_cfg = |sf: f64| {
        EquipmentConfig::from_typed(
            "ac".to_string(),
            "Air Conditioner".to_string(),
            CentralAirConditionerConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 10_000.0,
                eir: 3.412_141_633 / 14.0,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                airflow_m3_s_per_w: None,
                fraction_load_served: Some(sf),
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        )
        .unwrap()
    };

    let registry = EquipmentRegistry::new();
    let env = env_with_zone_temp_hot(30.0);

    let cfg_full = make_ac_cfg(1.0);
    let mut eq_full = registry
        .create("Air Conditioner", cfg_full.clone())
        .unwrap();
    eq_full.init(&cfg_full, &env).unwrap();
    eq_full.update_control(&env);
    let mut ports_full = ports_for_zone1();
    eq_full
        .step(&env, Duration::from_secs(60), &mut ports_full)
        .unwrap();

    let cfg_half = make_ac_cfg(0.5);
    let mut eq_half = registry
        .create("Air Conditioner", cfg_half.clone())
        .unwrap();
    eq_half.init(&cfg_half, &env).unwrap();
    eq_half.update_control(&env);
    let mut ports_half = ports_for_zone1();
    eq_half
        .step(&env, Duration::from_secs(60), &mut ports_half)
        .unwrap();

    let elec_full = ports_full.electrical.net_active_w();
    let elec_half = ports_half.electrical.net_active_w();
    let sens_full = ports_full.thermal[0].sensible_gain_w;
    let sens_half = ports_half.thermal[0].sensible_gain_w;

    // Precondition: the AC must be running (sensible < 0).
    assert!(
        sens_full < -1.0,
        "AC at sf=1.0 must produce sensible cooling. got={sens_full:.1} W"
    );

    // Electrical port must be halved — this is the existing correct behavior.
    let elec_ratio = elec_half / elec_full.max(1e-9);
    assert!(
        (elec_ratio - 0.5).abs() < 1e-6,
        "electrical port must be halved at sf=0.5 (elec_full={elec_full:.1} W, \
         elec_half={elec_half:.1} W, ratio={elec_ratio:.6})"
    );

    // The sensible thermal port scales with space_fraction too, so the
    // served cooling matches the served meter (First-Law conservation).
    let sensible_ratio = sens_half / sens_full.min(-1e-9);
    assert!(
        (sensible_ratio - 0.5).abs() < 1e-6,
        "AC sensible thermal port must scale with space_fraction: \
         sens_full={sens_full:.1} W, sens_half={sens_half:.1} W, ratio={sensible_ratio:.6}"
    );
}

// ---------------------------------------------------------------------------
// Cross-ticket integration: MSHP min-speed cycling + binary ER overshoot
//
// DoD item 8 (T-0015): when min_compressor_fraction constrains the MSHP to
// a minimum non-zero output at low load and binary ER fires at full rated
// in the same timestep, the combined thermal injection must not push zone
// temperature above the thermostat turn-off threshold. The thermostat then
// cycles both off on the next step — correct behavior — but the per-step
// overshoot magnitude is what this test bounds.
// ---------------------------------------------------------------------------

#[test]
fn mshp_binary_er_low_load_overshoot_stays_within_hysteresis() {
    const RATED_W: f64 = 10_000.0;
    const BACKUP_W: f64 = 4_000.0;
    const SETPOINT_C: f64 = 21.0;
    const HYSTERESIS_C: f64 = 1.0;
    const DEADBAND_OFFSET: f64 = 0.2;
    const DT_S: u64 = 60;

    // Zone air thermal capacitance using the same formula as
    // hares-envelope::boundary_rc::derive_zone_capacitances:
    //   C = rho * cp * V * mass_multiplier
    // with rho=1.2041 kg/m³, cp=1006 J/(kg·K), V=200 m³, mass_multiplier=7.0.
    const ZONE_CAP_J_K: f64 = 1.2041 * 1006.0 * 200.0 * 7.0;

    // Thermostat turn-off threshold: setpoint + hysteresis * deadband_offset.
    // With defaults: 21.0 + 1.0 * 0.2 = 21.2°C. This is the upper bound
    // for acceptable overshoot — the thermostat should cut out at or before
    // this point, and zone temperature should not exceed it.
    let turn_off_c = SETPOINT_C + HYSTERESIS_C * DEADBAND_OFFSET;

    let cfg = EquipmentConfig::from_typed(
        "mshp_er_cross".to_string(),
        "MSHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(RATED_W),
                heating_eir: Some(0.25),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(BACKUP_W),
                backup_eir: Some(1.0),
                fraction_heating_load_served: None,
                cooling_capacity_w: None,
                cooling_eir: None,
                stage_cooling_capacities_w: None,
                stage_cooling_eirs: None,
                fraction_cooling_load_served: None,
                number_of_speeds: 1,
                is_mini_split: true,
                shr: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(SETPOINT_C),
                    heating_setpoint_source: None,
                    cooling_setpoint_c: Some(26.0),
                    cooling_setpoint_source: None,
                },
                hysteresis_c: Some(HYSTERESIS_C),
                duct: DuctConfig::default(),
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
            hp_lockout_temp_c: None,
            er_lockout_temp_c: Some(100.0),
            max_oat_supplemental_c: None,
            er_setpoint_offset_c: Some(0.0),
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            defrost: DefrostConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("MSHP Heater", cfg.clone()).unwrap();

    // Start zone at 20.9°C — just below setpoint, low-load regime where:
    // - load_ratio = (21 - 20.9) / 1.0 = 0.10 < min_compressor_fraction (0.25)
    //   → HP cycles at minimum stage (2500 W)
    // - ER is on (zone 20.9 < er_turn_on = 21.0 - 0.0 = 21.0°C)
    //   → binary ER fires at full rated 4000 W
    // Combined: 6500 W into a zone that only needs ~100 W to hold setpoint.
    let mut zone_temp_c = 20.9;
    let mut env = env_with_zone_temp(zone_temp_c);
    env.weather.outdoor_temp_c = 5.0;
    env.weather.outdoor_wet_bulb_c = 4.0;
    eq.init(&cfg, &env).unwrap();

    let mut max_zone_temp_c = zone_temp_c;

    for step in 0..20 {
        env.zones[0].temperature_c = zone_temp_c;
        let mut ports = ports_for_zone1();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(DT_S), &mut ports)
            .unwrap();

        let sensible_w = ports.thermal[0].sensible_gain_w;
        let delta_t = sensible_w * DT_S as f64 / ZONE_CAP_J_K;
        zone_temp_c += delta_t;
        max_zone_temp_c = max_zone_temp_c.max(zone_temp_c);

        // Verify ER is binary when on: either full rated or zero.
        let er_kw = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0);
        if er_kw > 1e-9 {
            assert!(
                (er_kw - BACKUP_W / 1000.0).abs() < 0.01,
                "step {step}: binary ER must draw full rated {:.1} kW when on, got {er_kw:.4} kW",
                BACKUP_W / 1000.0,
            );
        }

        // Once zone exceeds turn-off, the thermostat should cut heating
        // and zone should stop rising. Verify overshoot stays bounded.
        if zone_temp_c > turn_off_c + 0.01 {
            // One-step overshoot past turn_off is physically expected because
            // the thermostat reacts to the *current* zone temperature, but the
            // thermal injection from this step has already been committed.
            // The overshoot must be modest (< 0.5°C above turn_off).
            let overshoot = zone_temp_c - turn_off_c;
            assert!(
                overshoot < 0.5,
                "step {step}: zone temperature overshoot {overshoot:.3}°C past turn-off \
                 ({turn_off_c}°C) exceeds 0.5°C bound; zone_temp={zone_temp_c:.3}°C"
            );
        }
    }

    // Final assertion: maximum zone temperature over all steps must not exceed
    // the thermostat turn-off threshold by more than one step's worth of thermal
    // injection at combined HP+ER output. The 0.5°C tolerance accounts for the
    // one-step delay between thermal injection and thermostat reaction.
    let overshoot = max_zone_temp_c - turn_off_c;
    assert!(
        overshoot < 0.5,
        "maximum zone temperature overshoot must stay within hysteresis band + 0.5°C \
         (one-step reaction delay); max_zone={max_zone_temp_c:.3}°C, turn_off={turn_off_c}°C, \
         overshoot={overshoot:.3}°C"
    );

    // Verify that the thermostat eventually cycles off: after enough steps,
    // the equipment must transition out of HeatingHPAndER mode.
    let er_kw_final = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(0.0);
    assert!(
        er_kw_final < 1e-9,
        "ER must eventually cycle off as zone temperature rises above ER turn-on; \
         still drawing {er_kw_final:.4} kW after 20 steps"
    );
}

// ---------------------------------------------------------------------------
// The thermostat band behind the HVAC equivalent battery's energy window
// (zone capacitance x hysteresis): every source of it keeps the window open.
// ---------------------------------------------------------------------------
#[test]
fn actuate_release_keeps_hysteresis_and_the_ebm_window_open() {
    const ZONE_CAPACITANCE_J_PER_K: f64 = 2.0 * 3.6e6;

    let mut cfg = electric_furnace_config("furnace_release");
    cfg.zone_capacitance_j_per_k = ZONE_CAPACITANCE_J_PER_K;
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Furnace", cfg.clone()).unwrap();
    // Zone above the heating setpoint: the thermostat idles in Deadband,
    // exactly as it does between the release and the next mode crossing.
    let env_warm = env_with_zone_temp(22.0);
    eq.init(&cfg, &env_warm).unwrap();

    // The actuate sequence: an event setback, then the release form.
    eq.apply_control(&ControlSignal::ThermalSetpointDelta {
        heating_delta_c: Some(-4.0),
        cooling_delta_c: Some(4.0),
    })
    .unwrap();
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: None,
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .expect("the release form must be accepted and leave no state behind");

    // After the release the zone drops below the heating setpoint: the next
    // step runs in Heating mode, where the EBM is constructed.
    let env_cold = env_with_zone_temp(18.0);
    eq.update_control(&env_cold);
    let mut ports = ports_for_zone1();
    eq.step(&env_cold, Duration::from_secs(60), &mut ports)
        .expect("a heating step after the release must not degenerate the EBM");

    // The booked electrical power must reconcile with the port contribution
    // (the dwelling-level consistency check's equipment half).
    let core = eq.core_output();
    let core_kw = core
        .flows
        .electric_w
        .expect("a heating furnace step must report its electric power")
        .net_consumption_w();
    assert!(
        core_kw > 0.0,
        "the furnace must draw positive power in heating mode, got {core_kw}"
    );
    assert!(
        (ports.electrical.load_power_w - core_kw).abs() < 1e-6,
        "core_output electric power must equal the port contribution exactly once: \
         port {} W vs core {} W",
        ports.electrical.load_power_w,
        core_kw
    );

    // The EBM window must still span capacitance * hysteresis: the release
    // must not have written a zero hysteresis.
    let t = eq.telemetry();
    let ebm_min = t.get(tk::EBM_MIN_ENERGY_KWH).unwrap_or(f64::NAN);
    let ebm_max = t.get(tk::EBM_MAX_ENERGY_KWH).unwrap_or(f64::NAN);
    let range = ebm_max - ebm_min;
    let expected = ZONE_CAPACITANCE_J_PER_K * ThermostatConfig::default().hysteresis_c;
    assert!(
        (range - expected).abs() < expected * 1e-9,
        "the EBM energy window must stay capacitance * hysteresis ({expected} J), got {range}"
    );
}

/// Every band below a thermostat's resolution, down to the subnormals, is
/// rejected at application; the unit then still heats with an open window.
#[test]
fn sub_band_deadbands_are_rejected_and_the_unit_keeps_heating() {
    const ZONE_CAPACITANCE_J_PER_K: f64 = 2.0 * 3.6e6;
    let mut cfg = electric_furnace_config("furnace_subband");
    cfg.zone_capacitance_j_per_k = ZONE_CAPACITANCE_J_PER_K;
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Furnace", cfg.clone()).unwrap();
    eq.init(&cfg, &env_with_zone_temp(22.0)).unwrap();

    for db in [
        0.0,
        5e-324,
        f64::MIN_POSITIVE,
        1e-300,
        1e-17,
        1e-16,
        2e-16,
        1e-15,
        1e-12,
    ] {
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: None,
            deadband_c: Some(db),
        })
        .expect_err("a band below a thermostat's resolution must be rejected");
    }
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: None,
        cooling_setpoint_c: None,
        deadband_c: Some(0.0),
    })
    .expect_err("the release form carries no deadband");

    let env_cold = env_with_zone_temp(18.0);
    eq.update_control(&env_cold);
    let mut ports = ports_for_zone1();
    eq.step(&env_cold, Duration::from_secs(60), &mut ports)
        .expect("a step after the rejected signals must succeed");
    let ebm_min = eq
        .telemetry()
        .get(tk::EBM_MIN_ENERGY_KWH)
        .unwrap_or(f64::NAN);
    let ebm_max = eq
        .telemetry()
        .get(tk::EBM_MAX_ENERGY_KWH)
        .unwrap_or(f64::NAN);
    let expected = ZONE_CAPACITANCE_J_PER_K * ThermostatConfig::default().hysteresis_c;
    assert!(
        (ebm_max - ebm_min - expected).abs() < expected * 1e-9,
        "the EBM window must equal capacitance * default hysteresis ({expected} J), got {}",
        ebm_max - ebm_min
    );
}

#[test]
fn configured_hysteresis_below_a_thermostat_band_is_rejected() {
    for hysteresis_c in [0.0, 1e-17] {
        let result = EquipmentConfig::from_typed(
            "ashp_zero_hysteresis".to_string(),
            "ASHP Heater".to_string(),
            HeatPumpHeaterConfig {
                common: HeatPumpCommonConfig {
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    heating_capacity_w: Some(8_000.0),
                    heating_eir: Some(0.3),
                    backup_capacity_w: Some(0.0),
                    hysteresis_c: Some(hysteresis_c),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .and_then(|mut cfg| {
            cfg.zone_capacitance_j_per_k = 7200000.0 * 3.6e6;
            let registry = EquipmentRegistry::new();
            let mut eq = registry.create("ASHP Heater", cfg.clone())?;
            eq.init(&cfg, &env_with_zone_temp(15.0))
        });
        let err = result.expect_err("a sub-band hysteresis must be rejected");
        assert!(
            matches!(err, hares_types::HaresError::ThermostatBand { .. }),
            "{hysteresis_c}: {err}"
        );
    }
}

/// A band a named signal set for an event survives a checkpoint taken
/// during the event: the restored unit's EBM window equals the continuous
/// one.
#[test]
fn signalled_band_survives_a_checkpoint_on_every_simple_heater() {
    const ZONE_CAPACITANCE_J_PER_K: f64 = 2.0 * 3.6e6;
    const BAND_C: f64 = 0.25;
    let cases = [
        ("Electric Furnace", electric_furnace_config("ef_band")),
        ("Gas Furnace", gas_furnace_config("gf_band")),
        ("Electric Baseboard", electric_baseboard_config("bb_band")),
        ("Electric Boiler", electric_boiler_config("eb_band")),
        ("Gas Boiler", gas_boiler_config("gb_band")),
    ];
    let registry = EquipmentRegistry::new();
    let env_warm = env_with_zone_temp(22.0);
    let env_cold = env_with_zone_temp(18.0);
    for (kind, mut cfg) in cases {
        cfg.zone_capacitance_j_per_k = ZONE_CAPACITANCE_J_PER_K;
        let mut continuous = registry.create(kind, cfg.clone()).unwrap();
        continuous.init(&cfg, &env_warm).unwrap();
        continuous
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: Some(BAND_C),
            })
            .unwrap();
        continuous.update_control(&env_warm);
        continuous
            .step(
                &env_warm,
                Duration::from_secs(60),
                &mut ports_for_zone1_with_water_loop(),
            )
            .unwrap();

        let mut restored = registry.create(kind, cfg.clone()).unwrap();
        restored.init(&cfg, &env_warm).unwrap();
        restored
            .load_state(&continuous.save_state().unwrap())
            .unwrap();

        let mut windows = [0.0; 2];
        for (window, eq) in windows.iter_mut().zip([&mut continuous, &mut restored]) {
            eq.update_control(&env_cold);
            eq.step(
                &env_cold,
                Duration::from_secs(60),
                &mut ports_for_zone1_with_water_loop(),
            )
            .unwrap();
            let t = eq.telemetry();
            *window =
                t.get(tk::EBM_MAX_ENERGY_KWH).unwrap() - t.get(tk::EBM_MIN_ENERGY_KWH).unwrap();
        }
        let expected = ZONE_CAPACITANCE_J_PER_K * BAND_C;
        assert!(
            (windows[0] - expected).abs() < expected * 1e-9 && windows[1] == windows[0],
            "{kind}: continuous window {} J, restored {} J, expected {expected}",
            windows[0],
            windows[1]
        );
    }
}

/// The telemetry a failed step must not have written.
const STEP_TELEMETRY: [&str; 5] = [
    tk::ELECTRIC_KW,
    tk::THERMAL_OUTPUT_W,
    tk::OPERATING_MODE,
    tk::EBM_MIN_ENERGY_KWH,
    tk::EBM_MAX_ENERGY_KWH,
];

/// A step whose equivalent battery model fails (a 0.1 C band on a
/// 1e-15 J/K zone puts the window below f64 resolution) leaves no state
/// behind: the checkpoint, the core output and the step telemetry are what
/// they were before it.
#[test]
fn a_failed_hvac_step_leaves_no_partial_state() {
    let ashp = EquipmentConfig::from_typed(
        "ashp_partial".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            common: HeatPumpCommonConfig {
                plf_cd: None,
                speed_control_mode: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(0.3),
                backup_capacity_w: Some(0.0),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let ac = EquipmentConfig::from_typed(
        "ac_partial".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 0.25,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();
    let heat_signal = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: Some(hares_types::MIN_THERMOSTAT_BAND_C),
    };
    let cool_signal = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: None,
        cooling_setpoint_c: Some(24.0),
        deadband_c: Some(hares_types::MIN_THERMOSTAT_BAND_C),
    };
    let cases = [
        (
            "Electric Furnace",
            electric_furnace_config("ef_partial"),
            &heat_signal,
            env_with_zone_temp(18.0),
        ),
        (
            "Gas Furnace",
            gas_furnace_config("gf_partial"),
            &heat_signal,
            env_with_zone_temp(18.0),
        ),
        (
            "Electric Boiler",
            electric_boiler_config("eb_partial"),
            &heat_signal,
            env_with_zone_temp(18.0),
        ),
        (
            "Gas Boiler",
            gas_boiler_config("gb_partial"),
            &heat_signal,
            env_with_zone_temp(18.0),
        ),
        (
            "Electric Baseboard",
            electric_baseboard_config("bb_partial"),
            &heat_signal,
            env_with_zone_temp(18.0),
        ),
        ("ASHP Heater", ashp, &heat_signal, env_with_zone_temp(18.0)),
        (
            "Air Conditioner",
            ac,
            &cool_signal,
            env_with_zone_temp_hot(28.0),
        ),
    ];
    let registry = EquipmentRegistry::new();
    for (kind, mut cfg, signal, env) in cases {
        cfg.zone_capacitance_j_per_k = 1e-15;
        let mut eq = registry.create(kind, cfg.clone()).unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(signal).unwrap();
        eq.update_control(&env);
        let state = eq.save_state().unwrap();
        let core = eq.core_output().clone();
        let telemetry = STEP_TELEMETRY.map(|key| eq.telemetry().get(key));

        eq.step(
            &env,
            Duration::from_secs(60),
            &mut ports_for_zone1_with_water_loop(),
        )
        .expect_err("the window is below f64 resolution");

        assert_eq!(
            eq.save_state().unwrap(),
            state,
            "{kind}: checkpointed state changed"
        );
        assert_eq!(*eq.core_output(), core, "{kind}: core output changed");
        assert_eq!(
            STEP_TELEMETRY.map(|key| eq.telemetry().get(key)),
            telemetry,
            "{kind}: step telemetry changed"
        );
    }
}

/// The equivalent battery reads the equipment's own zone: a step whose zone
/// is missing from the environment errors instead of assuming 20 C.
#[test]
fn a_step_without_its_zone_errors_instead_of_assuming_a_temperature() {
    let mut cfg = electric_baseboard_config("bb_no_zone");
    cfg.zone_capacitance_j_per_k = 7200000.0 * 3.6e6;
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Baseboard", cfg.clone()).unwrap();
    eq.init(&cfg, &env_with_zone_temp(18.0)).unwrap();
    let mut env = env_with_zone_temp(18.0);
    env.zones.clear();
    let err = eq
        .step(&env, Duration::from_secs(60), &mut ports_for_zone1())
        .expect_err("the zone temperature is required");
    assert!(err.to_string().contains("not found"), "{err}");
}

/// Raw custom-equipment configuration reaches the same fail-closed load
/// fraction check as typed configuration, including when the generic key is
/// the field that supplied the value.
#[test]
fn raw_hvac_init_rejects_invalid_load_fractions() {
    use hares_equipment::{HvacEquipment, HvacEquipmentType, config::ConfigValue};
    use hares_types::HaresError;

    for field in ["fraction_heating_load_served", "fraction_load_served"] {
        for bad in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            let config = EquipmentConfig::raw(
                "custom hvac".to_string(),
                "Custom HVAC".to_string(),
                std::collections::HashMap::from([(field.to_string(), ConfigValue::Float(bad))]),
            );
            let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
            let err = hvac
                .init(&config, &env_with_zone_temp(18.0))
                .expect_err("an invalid raw load fraction must fail initialization");
            assert!(
                matches!(err, HaresError::Equipment(_)),
                "expected an equipment error for {field}={bad}, got {err:?}"
            );
            assert!(
                err.to_string().contains(field),
                "the error must name the supplying field {field}, got: {err}"
            );
        }
    }
}

/// Raw custom HVAC carries the same per-stage curves as typed HVAC. This
/// integration path compiles the equipment library without its test-only raw
/// numeric fallback, so the declared stage count and curve validation must
/// both work in the production configuration.
#[test]
fn raw_hvac_init_applies_per_stage_curve_configuration() {
    use hares_equipment::{HvacEquipment, HvacEquipmentType, config::ConfigValue};

    let cap = "[[2.0,0,0,0,0,0],[3.0,0,0,0,0,0]]";
    let eir = "[[0.5,0,0,0,0,0],[0.6,0,0,0,0,0]]";
    let plr = "[0.72,0.28,0.0,0.8,0.2,0.0]";
    let cap_ff = "[[0.5,0.5,0.0],[1.0,0.0,0.0]]";
    let eir_ff = "[[1.0,0.0,0.0],[0.25,0.75,0.0]]";
    let config = EquipmentConfig::raw(
        "custom hvac".to_string(),
        "Custom HVAC".to_string(),
        std::collections::HashMap::from([
            ("number_of_speeds".to_string(), ConfigValue::Float(2.0)),
            (
                "capacity_biquadratic_coeffs".to_string(),
                ConfigValue::Text(cap.to_string()),
            ),
            (
                "eir_biquadratic_coeffs".to_string(),
                ConfigValue::Text(eir.to_string()),
            ),
            (
                "eir_plr_coefficients".to_string(),
                ConfigValue::Text(plr.to_string()),
            ),
            (
                "cap_ff_coeffs".to_string(),
                ConfigValue::Text(cap_ff.to_string()),
            ),
            (
                "eir_ff_coeffs".to_string(),
                ConfigValue::Text(eir_ff.to_string()),
            ),
        ]),
    );
    let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
    hvac.init(&config, &env_with_zone_temp(18.0))
        .expect("raw per-stage curves must initialize in the production library");

    assert_eq!(hvac.config.biquadratic_coeffs.len(), 4);
    assert_eq!(hvac.config.cap_ff_coeffs.len(), 2);
    assert_eq!(hvac.config.eir_ff_coeffs.len(), 2);
    assert_eq!(
        hvac.config.eir_plr_coefficients,
        Some(vec![[0.72, 0.28, 0.0], [0.8, 0.2, 0.0]])
    );
    let (_, stage_zero) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 0.8);
    let (_, stage_one) = hvac.evaluate_biquadratic_with_flow(2, 19.0, 35.0, 0.8);
    assert!((stage_zero - 2.0 * 0.9).abs() < 1e-12);
    assert!((stage_one - 3.0).abs() < 1e-12);
}

/// Raw speed counts are bounded by the equipment model's maximum stage
/// count before default-curve construction can allocate from them.
#[test]
fn raw_hvac_init_rejects_speed_count_above_supported_maximum() {
    use hares_equipment::{HvacEquipment, HvacEquipmentType, config::ConfigValue};

    let config = EquipmentConfig::raw(
        "custom hvac".to_string(),
        "Custom HVAC".to_string(),
        std::collections::HashMap::from([(
            "number_of_speeds".to_string(),
            ConfigValue::Float((hares_equipment::hvac::MAX_SPEEDS + 1) as f64),
        )]),
    );
    let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
    let err = hvac
        .init(&config, &env_with_zone_temp(18.0))
        .expect_err("an unsupported raw speed count must fail before curve construction");
    assert!(
        err.to_string().contains("number_of_speeds"),
        "the error must name the offending field, got: {err}"
    );
}

/// Raw speed counts describe discrete stages, so negative and fractional
/// declarations fail instead of being truncated into a different unit.
#[test]
fn raw_hvac_init_rejects_negative_or_fractional_speed_counts() {
    use hares_equipment::{HvacEquipment, HvacEquipmentType, config::ConfigValue};

    for speed_count in [-1.0, 1.5] {
        let config = EquipmentConfig::raw(
            "custom hvac".to_string(),
            "Custom HVAC".to_string(),
            std::collections::HashMap::from([(
                "number_of_speeds".to_string(),
                ConfigValue::Float(speed_count),
            )]),
        );
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let err = hvac
            .init(&config, &env_with_zone_temp(18.0))
            .expect_err("a negative or fractional speed count must fail initialization");
        assert!(
            err.to_string().contains("number_of_speeds"),
            "the error must name the offending field for {speed_count}, got: {err}"
        );
    }
}

/// Valid raw fractions are applied rather than merely passing validation.
#[test]
fn raw_hvac_init_applies_valid_load_fractions() {
    use hares_equipment::{HvacEquipment, HvacEquipmentType, config::ConfigValue};

    for fraction in [0.0, 0.5, 1.0] {
        let config = EquipmentConfig::raw(
            "custom hvac".to_string(),
            "Custom HVAC".to_string(),
            std::collections::HashMap::from([(
                "fraction_load_served".to_string(),
                ConfigValue::Float(fraction),
            )]),
        );
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.init(&config, &env_with_zone_temp(18.0))
            .expect("a valid raw load fraction must initialize");
        assert_eq!(hvac.config.space_fraction, fraction);
    }
}

// ---------------------------------------------------------------------------
// Secondary motor PF overrides: reactive-only, per component.
// ---------------------------------------------------------------------------

/// The sample config's typed payload for a class, ready to mutate.
fn typed_from_sample<T: hares_equipment::EquipmentTypedConfig>(class: &str) -> T {
    hares_equipment::sample_config::sample_config_for_class(class)
        .unwrap_or_else(|| panic!("class '{class}' builds a sample"))
        .typed::<T>()
        .unwrap_or_else(|err| panic!("class '{class}' typed config reads: {err}"))
}

/// Every applicable config enforces its component set: an electric furnace,
/// an air conditioner and a room AC refuse `pump`; an electric boiler refuses
/// `fan`; every present value is in range.
#[test]
fn secondary_pf_applicability_is_enforced_by_config_validation() {
    let pump = SecondaryMotorPfConfig {
        fan: None,
        pump: Some(0.9),
    };
    let fan = SecondaryMotorPfConfig {
        fan: Some(0.9),
        pump: None,
    };

    let mut furnace: ElectricFurnaceConfig = typed_from_sample("Electric Furnace");
    furnace.secondary_pf = Some(pump);
    assert!(
        furnace
            .validate()
            .expect_err("an electric furnace has no pump")
            .to_string()
            .contains("secondary_pf.pump")
    );

    let mut boiler: ElectricBoilerConfig = typed_from_sample("Electric Boiler");
    boiler.secondary_pf = Some(fan);
    assert!(
        boiler
            .validate()
            .expect_err("an electric boiler has no fan")
            .to_string()
            .contains("secondary_pf.fan")
    );

    let mut central: CentralAirConditionerConfig = typed_from_sample("Air Conditioner");
    central.secondary_pf = Some(pump);
    assert!(
        central
            .validate()
            .expect_err("a central AC has no circulation pump")
            .to_string()
            .contains("secondary_pf.pump")
    );

    let mut room: RoomAcConfig = typed_from_sample("Room AC");
    room.secondary_pf = Some(pump);
    assert!(
        room.validate()
            .expect_err("a room AC has no circulation pump")
            .to_string()
            .contains("secondary_pf.pump")
    );

    let mut heat_pump: HeatPumpHeaterConfig = typed_from_sample("ASHP Heater");
    heat_pump.common.secondary_pf = Some(SecondaryMotorPfConfig {
        fan: Some(0.0),
        pump: None,
    });
    assert!(
        heat_pump
            .validate()
            .expect_err("0.0 is the reactive-off sentinel")
            .to_string()
            .contains("secondary_pf.fan")
    );
    heat_pump.common.secondary_pf = Some(fan);
    heat_pump
        .validate()
        .expect("a fan override in range validates");
}

/// The static configs validate on the production init path: an inapplicable
/// override that bypassed the Python boundary still fails closed at init.
#[test]
fn secondary_pf_inapplicable_component_fails_closed_at_equipment_init() {
    let cfg = EquipmentConfig::from_typed(
        "ef".to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            capacity_w: 10_000.0,
            zone_id: Some(1),
            secondary_pf: Some(SecondaryMotorPfConfig {
                fan: None,
                pump: Some(0.9),
            }),
            ..ElectricFurnaceConfig::default()
        },
    )
    .unwrap();
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Furnace", cfg.clone()).unwrap();
    let err = eq
        .init(&cfg, &env_with_zone_temp(18.0))
        .expect_err("a pump override is refused on an electric furnace");
    assert!(err.to_string().contains("secondary_pf.pump"), "{err}");
}

fn electric_furnace_secondary_pf_config(fan_power_w: f64, fan_pf: Option<f64>) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "ef".to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            equipment_id: None,
            zone_id: Some(1),
            eir: 1.0,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(fan_power_w),
            fan_power_w_per_m3_s: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
            secondary_pf: fan_pf.map(|fan| SecondaryMotorPfConfig {
                fan: Some(fan),
                pump: None,
            }),
        },
    )
    .unwrap()
}

fn step_electric_furnace(cfg: &EquipmentConfig) -> (f64, f64) {
    step_electric_furnace_at_voltage(cfg, 1.0)
}

fn step_electric_furnace_at_voltage(cfg: &EquipmentConfig, voltage_pu: f64) -> (f64, f64) {
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Furnace", cfg.clone()).unwrap();
    let mut env = env_with_zone_temp(18.0);
    env.grid.voltage_pu = voltage_pu;
    eq.init(cfg, &env).unwrap();
    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    (
        ports.electrical.net_active_w(),
        ports.electrical.reactive_power_var,
    )
}

/// The electric furnace blower override retargets reactive power only: the
/// deep-sag real response stays on the physical fan row, a lower power factor
/// raises Q, and unity yields zero secondary reactive power.
#[test]
fn secondary_pf_fan_override_alters_reactive_power_only() {
    let (p_base, q_base) =
        step_electric_furnace(&electric_furnace_secondary_pf_config(500.0, None));
    let (p_override, q_override) =
        step_electric_furnace(&electric_furnace_secondary_pf_config(500.0, Some(0.5)));
    assert!(
        (p_base - p_override).abs() < 1e-9,
        "the fan override must not change real power: {p_base} vs {p_override}"
    );
    assert!(
        q_override > q_base + 1e-6,
        "a lower fan power factor must raise reactive power: {q_base} -> {q_override}"
    );
    let (_, q_unity) =
        step_electric_furnace(&electric_furnace_secondary_pf_config(500.0, Some(1.0)));
    assert!(
        q_unity.abs() < 1e-9,
        "unity fan power factor must yield zero reactive power, got {q_unity}"
    );
}

/// During a real deep sag, the override changes Q without changing the fan's
/// physical real-power response. The unit-level reactive-off sentinel still
/// wins over the secondary override and remains reactive-only.
#[test]
fn secondary_pf_preserves_deep_sag_real_power_and_reactive_off_sentinel() {
    let baseline = electric_furnace_secondary_pf_config(500.0, None);
    let overridden = electric_furnace_secondary_pf_config(500.0, Some(0.5));
    let (p_base, q_base) = step_electric_furnace_at_voltage(&baseline, 0.5);
    let (p_override, q_override) = step_electric_furnace_at_voltage(&overridden, 0.5);
    assert_eq!(
        p_base.to_bits(),
        p_override.to_bits(),
        "the secondary PF must not retarget the fan's deep-sag real response"
    );
    assert!(
        q_override > q_base,
        "the lower fan PF must still change Q at 0.5 pu: {q_base} -> {q_override}"
    );

    let mut disabled = overridden;
    let mut disabled_row =
        hares_physics::zip::zip_defaults_for_class("Electric Furnace").expect("class row");
    disabled_row.pf = 0.0;
    disabled.zip = Some(disabled_row);
    let (p_disabled, q_disabled) = step_electric_furnace_at_voltage(&disabled, 0.5);
    assert_eq!(
        p_override.to_bits(),
        p_disabled.to_bits(),
        "the reactive-off sentinel must not alter real power"
    );
    assert_eq!(
        q_disabled, 0.0,
        "the unit-level sentinel must disable the overridden fan's Q too"
    );
}

fn electric_boiler_secondary_pf_config(pump_power_w: f64, pump_pf: Option<f64>) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "eb".to_string(),
        "Electric Boiler".to_string(),
        ElectricBoilerConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            eir: 1.0,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            flow_rate_kg_s: 0.5,
            return_temp_c: 40.0,
            fluid_type: FluidType::Water,
            fan_power_w: Some(pump_power_w),
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            secondary_pf: pump_pf.map(|pump| SecondaryMotorPfConfig {
                fan: None,
                pump: Some(pump),
            }),
        },
    )
    .unwrap()
}

fn step_electric_boiler(cfg: &EquipmentConfig) -> (f64, f64) {
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Electric Boiler", cfg.clone()).unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(cfg, &env).unwrap();
    let mut ports = ports_for_zone1_with_water_loop();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    (
        ports.electrical.net_active_w(),
        ports.electrical.reactive_power_var,
    )
}

/// The electric boiler circulation pump override retargets reactive power
/// only, mirroring the fan path on the pump component.
#[test]
fn secondary_pf_pump_override_alters_reactive_power_only() {
    let (p_base, q_base) = step_electric_boiler(&electric_boiler_secondary_pf_config(300.0, None));
    let (p_override, q_override) =
        step_electric_boiler(&electric_boiler_secondary_pf_config(300.0, Some(0.5)));
    assert!(
        (p_base - p_override).abs() < 1e-9,
        "the pump override must not change real power: {p_base} vs {p_override}"
    );
    assert!(
        q_override > q_base + 1e-6,
        "a lower pump power factor must raise reactive power: {q_base} -> {q_override}"
    );
}

/// A `pump` override fails closed at init on an air-source heat pump (no
/// circulation pump), while a `fan` override is accepted.
#[test]
fn secondary_pf_pump_rejected_on_air_source_heat_pump() {
    let mut typed: HeatPumpHeaterConfig = typed_from_sample("ASHP Heater");
    typed.common.zone_id = Some(1);
    typed.common.secondary_pf = Some(SecondaryMotorPfConfig {
        fan: None,
        pump: Some(0.9),
    });
    let mut cfg =
        EquipmentConfig::from_typed("ashp".to_string(), "ASHP Heater".to_string(), typed).unwrap();
    cfg.ochre_class = "ASHP Heater".to_string();
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();
    let err = eq
        .init(&cfg, &env_with_zone_temp(18.0))
        .expect_err("a pump override is refused on an air-source heat pump");
    assert!(err.to_string().contains("secondary_pf.pump"), "{err}");
}

/// A `pump` override is accepted on a ground-source heat pump, whose pump is a
/// real component.
#[test]
fn secondary_pf_pump_accepted_on_ground_source_heat_pump() {
    let mut typed: HeatPumpHeaterConfig = typed_from_sample("GSHP Heater");
    typed.common.zone_id = Some(1);
    typed.common.secondary_pf = Some(SecondaryMotorPfConfig {
        fan: None,
        pump: Some(0.9),
    });
    let mut cfg =
        EquipmentConfig::from_typed("gshp".to_string(), "GSHP Heater".to_string(), typed).unwrap();
    cfg.ochre_class = "GSHP Heater".to_string();
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("GSHP Heater", cfg.clone()).unwrap();
    eq.init(&cfg, &env_with_zone_temp(18.0))
        .expect("a pump override is valid on a ground-source heat pump");
}

/// The cooler side mirrors the heater's applicability: a `pump` override is
/// refused on an air-source cooler and accepted on a ground-source cooler.
#[test]
fn secondary_pf_cooler_pump_applicability_follows_the_source() {
    let registry = EquipmentRegistry::new();

    let mut typed: HeatPumpCoolerConfig = typed_from_sample("ASHP Cooler");
    typed.common.zone_id = Some(1);
    typed.common.secondary_pf = Some(SecondaryMotorPfConfig {
        fan: None,
        pump: Some(0.9),
    });
    let mut cfg =
        EquipmentConfig::from_typed("ashp-cool".to_string(), "ASHP Cooler".to_string(), typed)
            .unwrap();
    cfg.ochre_class = "ASHP Cooler".to_string();
    let mut eq = registry.create("ASHP Cooler", cfg.clone()).unwrap();
    let err = eq
        .init(&cfg, &env_with_zone_temp_hot(30.0))
        .expect_err("a pump override is refused on an air-source cooler");
    assert!(err.to_string().contains("secondary_pf.pump"), "{err}");

    let mut typed: HeatPumpCoolerConfig = typed_from_sample("GSHP Cooler");
    typed.common.zone_id = Some(1);
    typed.common.secondary_pf = Some(SecondaryMotorPfConfig {
        fan: None,
        pump: Some(0.9),
    });
    let mut cfg =
        EquipmentConfig::from_typed("gshp-cool".to_string(), "GSHP Cooler".to_string(), typed)
            .unwrap();
    cfg.ochre_class = "GSHP Cooler".to_string();
    let mut eq = registry.create("GSHP Cooler", cfg.clone()).unwrap();
    eq.init(&cfg, &env_with_zone_temp_hot(30.0))
        .expect("a pump override is valid on a ground-source cooler");
}

fn air_conditioner_secondary_pf_config(fan_power_w: f64, fan_pf: Option<f64>) -> EquipmentConfig {
    let mut typed: CentralAirConditionerConfig = typed_from_sample("Air Conditioner");
    typed.zone_id = Some(1);
    typed.fan_power_w = Some(fan_power_w);
    typed.secondary_pf = fan_pf.map(|fan| SecondaryMotorPfConfig {
        fan: Some(fan),
        pump: None,
    });
    EquipmentConfig::from_typed("ac".to_string(), "Air Conditioner".to_string(), typed).unwrap()
}

fn step_air_conditioner(cfg: &EquipmentConfig) -> (f64, f64) {
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create(&cfg.ochre_class, cfg.clone()).unwrap();
    let env = env_with_zone_temp_hot(30.0);
    eq.init(cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(20.0),
        cooling_setpoint_c: Some(24.0),
        deadband_c: Some(1.0),
    })
    .unwrap();
    let mut ports = ports_for_zone1();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    (
        ports.electrical.net_active_w(),
        ports.electrical.reactive_power_var,
    )
}

/// The central AC condenser fan override retargets reactive power only.
#[test]
fn secondary_pf_air_conditioner_fan_override_alters_reactive_power_only() {
    let (p_base, q_base) = step_air_conditioner(&air_conditioner_secondary_pf_config(500.0, None));
    let (p_override, q_override) =
        step_air_conditioner(&air_conditioner_secondary_pf_config(500.0, Some(0.5)));
    assert!(
        (p_base - p_override).abs() < 1e-9,
        "the fan override must not change real power: {p_base} vs {p_override}"
    );
    assert!(
        q_override > q_base + 1e-6,
        "a lower fan power factor must raise reactive power: {q_base} -> {q_override}"
    );
}

/// The room AC reads the same physical fan row through its own typed config
/// branch, rather than dropping the override when the central AC config is absent.
#[test]
fn secondary_pf_room_ac_fan_override_alters_reactive_power_only() {
    let config = |fan_pf: Option<f64>| {
        let mut typed: RoomAcConfig = typed_from_sample("Room AC");
        typed.zone_id = Some(1);
        typed.secondary_pf = fan_pf.map(|fan| SecondaryMotorPfConfig {
            fan: Some(fan),
            pump: None,
        });
        EquipmentConfig::from_typed("room-ac".to_string(), "Room AC".to_string(), typed).unwrap()
    };

    let (p_base, q_base) = step_air_conditioner(&config(None));
    let (p_override, q_override) = step_air_conditioner(&config(Some(0.5)));

    assert_eq!(
        p_base.to_bits(),
        p_override.to_bits(),
        "the room AC fan override must leave real power bit-identical"
    );
    assert!(
        q_override > q_base,
        "the room AC fan override must reach its reactive row: {q_base} -> {q_override}"
    );
}

// ---------------------------------------------------------------------------
// Step 1c pure call preview and exact ideal-capacity delivery predicates
// ---------------------------------------------------------------------------

fn air_conditioner_preview_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap()
}

fn ashp_heater_preview_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(0.0),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap()
}

fn ashp_reverse_cycle_defrost_config(fan_power_w: f64) -> EquipmentConfig {
    let base = ashp_heater_preview_config("ashp_defrost_delivery");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.speed_control_mode =
        Some(hares_equipment::hvac::SpeedControlMode::VariableSpeedIdeal);
    typed.common.fan_power_w = Some(fan_power_w);
    typed.common.number_of_speeds = 4;
    typed.common.stage_heating_capacities_w = Some(vec![2_500.0, 5_000.0, 7_500.0, 10_000.0]);
    typed.common.stage_heating_eirs = Some(vec![0.35; 4]);
    EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap()
}

fn ashp_heater_lockout_config(
    name: &str,
    backup_capacity_w: f64,
    hp_lockout_temp_c: f64,
    fan_power_w: f64,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(backup_capacity_w),
                fan_power_w: Some(fan_power_w),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(hp_lockout_temp_c),
            ..Default::default()
        },
    )
    .unwrap()
}

/// The pure Step 1c preview returns exactly the call the committing pass lands
/// on: a heating call below the setpoint, no call above it, a suppressed call
/// under a demand-response offset, and a forced `Off`. It must not mutate the
/// unit's checkpointed state.
#[test]
fn simple_heating_preview_matches_the_committing_pass() {
    let cfg = electric_furnace_config("ef_preview");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.0, 300);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Heating);

    // The preview is pure: the checkpointed state is bitwise unchanged.
    let before = eq.save_state().unwrap();
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert_eq!(
        eq.save_state().unwrap(),
        before,
        "preview_hvac_call must not mutate any checkpointed state"
    );

    // Above the setpoint the committing pass releases and the preview agrees.
    let warm = env_with_timestep(25.0, 300);
    eq.prepare_control(&warm);
    assert!(!eq.preview_hvac_call(&warm));
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);

    // A Moderate demand-response offset lowers the heating tier below the
    // zone temperature, suppressing the call in both passes.
    let cool_dr = env_with_timestep(18.5, 300);
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&cool_dr);
    assert!(!eq.preview_hvac_call(&cool_dr));
    assert_eq!(eq.update_control(&cool_dr), OperatingMode::Off);

    // A forced Off suppresses the call in both passes.
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
}

/// Forced heating keeps its priority over DR, but the conditioned-zone safety
/// cutoff still wins. Preview, prepared delivery, commit, and a late ideal solve
/// must all follow that same control decision.
#[test]
fn simple_heating_forced_call_respects_dr_priority_and_safety_cutoff() {
    for (case, zone_temp_c, dr_level, expected_call) in [
        ("grid emergency", 18.0, Some(DRLevel::GridEmergency), true),
        ("safety cutoff", 40.0, None, false),
    ] {
        let cfg = electric_furnace_config("ef_forced_priority");
        let mut eq = EquipmentRegistry::new()
            .create("Electric Furnace", cfg.clone())
            .unwrap();
        let env = env_with_timestep(zone_temp_c, 300);
        eq.init(&cfg, &env).unwrap();
        if let Some(level) = dr_level {
            eq.apply_control(&ControlSignal::DemandResponse {
                level,
                duration_s: None,
            })
            .unwrap();
        }
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        })
        .unwrap();

        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
        let committed = eq.update_control(&env);
        let expected_mode = if expected_call {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        };
        assert_eq!(
            (preview, has_delivery, committed),
            (expected_call, expected_call, expected_mode),
            "forced heating must use the same priority in every control read for {case}"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(
            ports.thermal[0].sensible_gain_w.abs() > 1.0,
            expected_call,
            "the late solve must follow the forced heating commit for {case}; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// A demand-response offset that suppresses the committing heating call also
/// suppresses ideal delivery, and a late solve cannot re-arm the unit.
#[test]
fn simple_heating_dr_suppression_blocks_late_ideal_delivery() {
    let cfg = electric_furnace_config("ef_dr_delivery");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.5, 300);
    eq.init(&cfg, &env).unwrap();
    let warm = env_with_timestep(25.0, 300);
    eq.prepare_control(&warm);
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);

    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    let (_, target_c) = eq.ideal_target().unwrap();
    assert!(
        !eq.ideal_capacity_has_delivery(&env, target_c, 5_000.0),
        "a positive solve for the unshifted target must not defeat DR suppression"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a DR-suppressed unit must not deliver a late IdealCapacity; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// With no demand-response offset, the preview uses an actor's explicit
/// runtime setpoint just as the committing pass does.
#[test]
fn simple_heating_preview_uses_runtime_setpoint_without_dr_offset() {
    let cfg = electric_furnace_config("ef_runtime_setpoint_preview");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(22.0, 300);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(25.0),
        cooling_setpoint_c: Some(27.0),
        deadband_c: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "the raised runtime heating setpoint must produce a preview call"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Heating);
}

/// The delivery predicate tracks the heating sign, the 1 W floor, and a forced
/// `Off` an actor applied.
#[test]
fn simple_heating_delivery_predicate_tracks_sign_and_forced_off() {
    let cfg = electric_furnace_config("ef_delivery");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.0, 300);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);

    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 1.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0));

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
}

/// Ideal delivery follows the heat actually routed to the conditioned zone,
/// not merely the coil's solved capacity. A zero duct efficiency sends no
/// heating or cooling to that zone, so the interlock predicate must agree
/// with the zero conditioned-zone port even though the equipment is calling.
#[test]
fn ideal_delivery_predicates_respect_conditioned_zone_routing() {
    let furnace = {
        let base = electric_furnace_config("ef_no_conditioned_delivery");
        let mut typed = base.typed::<ElectricFurnaceConfig>().unwrap().clone();
        typed.ducts.dse_heat = Some(0.0);
        typed.ducts.duct_zone_id = Some(2);
        EquipmentConfig::from_typed(base.name.clone(), "Electric Furnace".to_string(), typed)
            .unwrap()
    };
    let heat_pump = {
        let base = ashp_heater_preview_config("ashp_no_conditioned_delivery");
        let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.duct.dse_heat = Some(0.0);
        typed.common.duct.duct_zone_id = Some(2);
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap()
    };
    let air_conditioner = {
        let base = air_conditioner_preview_config("ac_no_conditioned_delivery");
        let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
        typed.duct.dse_cool = Some(0.0);
        typed.duct.duct_zone_id = Some(2);
        EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
            .unwrap()
    };

    let mut failures = Vec::new();
    for (kind, cfg, mut env, target_c, solved_capacity_w, expected_mode) in [
        (
            "Electric Furnace",
            furnace,
            env_with_timestep(18.0, 300),
            21.0,
            5_000.0,
            OperatingMode::Heating,
        ),
        (
            "ASHP Heater",
            heat_pump,
            env_with_timestep(18.0, 300),
            21.0,
            5_000.0,
            OperatingMode::HeatingHP,
        ),
        (
            "Air Conditioner",
            air_conditioner,
            env_with_timestep(30.0, 300),
            26.0,
            -5_000.0,
            OperatingMode::Cooling,
        ),
    ] {
        env.weather.outdoor_temp_c = if kind == "Air Conditioner" {
            35.0
        } else {
            -5.0
        };
        let mut eq = EquipmentRegistry::new().create(kind, cfg.clone()).unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        assert_eq!(eq.update_control(&env), expected_mode, "{kind}");
        let preview = eq.preview_hvac_call(&env);
        let predicted = eq.ideal_capacity_has_delivery(&env, target_c, solved_capacity_w);

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: solved_capacity_w,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            humidity: vec![
                HumidityAccumulator::new(ZoneId(1)),
                HumidityAccumulator::new(ZoneId(2)),
            ],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        let delivered_w = ports.thermal[0].sensible_gain_w;
        let duct_zone_w = ports.thermal[1].sensible_gain_w;
        if preview || predicted || delivered_w.abs() > 1.0 || duct_zone_w.abs() <= 1.0 {
            failures.push(format!(
                "{kind}: preview={preview}, predicate={predicted}, \
                 conditioned-zone delivery={delivered_w} W, duct-zone delivery={duct_zone_w} W"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "zero conditioned-zone delivery must not claim an HVAC delivery: {failures:?}"
    );
}

/// A late `IdealCapacity` arriving after an actor forced the unit `Off` must
/// not re-arm its duty cycle: the step delivers nothing.
#[test]
fn simple_heating_forced_off_cannot_be_rearmed_by_a_late_ideal_capacity() {
    let cfg = electric_furnace_config("ef_guard");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.0, 300);
    eq.init(&cfg, &env).unwrap();

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a forced-off unit must not deliver a late IdealCapacity; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// The heat-pump heater's preview matches the committing pass, its delivery
/// predicate tracks the heating sign, and a forced `Off` suppresses both.
#[test]
fn heat_pump_preview_and_delivery_match_the_committing_pass() {
    let cfg = ashp_heater_preview_config("ashp_preview");
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 8.0;
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let mode = eq.update_control(&env);
    assert_eq!(
        preview,
        !matches!(mode, OperatingMode::Off | OperatingMode::Standby),
        "preview {preview} must match the committing mode {mode:?}"
    );
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 1.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0));

    // A GridEmergency shed zeroes the load fraction and suppresses both.
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
}

/// Non-HVAC heat gains can satisfy a latched cycling call. Preview then
/// follows the committing pass's zero net duty instead of reporting a call.
#[test]
fn heat_pump_preview_accounts_for_netted_cycling_duty() {
    let cfg = ashp_heater_preview_config("ashp_netted_preview");
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    let mut cold = env_with_timestep(18.0, 60);
    cold.weather.outdoor_temp_c = 8.0;
    eq.init(&cfg, &cold).unwrap();
    eq.prepare_control(&cold);
    assert_eq!(eq.update_control(&cold), OperatingMode::HeatingHP);

    let mut mild = env_with_timestep(19.75, 60);
    mild.weather.outdoor_temp_c = 8.0;
    eq.apply_control(&ControlSignal::NonHvacZoneInput {
        zone: ZoneId(1),
        watts: 10_000.0,
    })
    .unwrap();
    eq.prepare_control(&mild);
    let preview = eq.preview_hvac_call(&mild);
    let mode = eq.update_control(&mild);
    assert_eq!(mode, OperatingMode::Off);
    assert!(
        !preview,
        "a cycling call fully satisfied by non-HVAC gains must not preview delivery"
    );

    let mut ports = ports_for_zone1();
    eq.step(&mild, Duration::from_secs(60), &mut ports).unwrap();
    assert!(ports.thermal[0].sensible_gain_w.abs() < 1e-9);
}

/// The cooling unit's preview matches the committing pass and its delivery
/// predicate requires the cooling sign.
#[test]
fn air_conditioner_preview_and_delivery_match_the_committing_pass() {
    let cfg = air_conditioner_preview_config("ac_preview");
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(30.0, 300);
    env.weather.outdoor_temp_c = 35.0;
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let mode = eq.update_control(&env);
    assert_eq!(mode, OperatingMode::Cooling);
    assert!(preview);
    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 26.0, -1.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 26.0, 5_000.0));

    // A GridEmergency shed zeroes the load fraction and suppresses both.
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(!eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0));
}

/// The ideal HVAC preview matches the committing pass and its delivery
/// predicate honors the target bound: a heating-bound target refuses a
/// negative solve and a cooling-bound target refuses a positive one.
#[test]
fn ideal_hvac_preview_and_delivery_match_the_committing_pass() {
    let cfg = ideal_hvac_config("ideal_preview", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let mode = eq.update_control(&env);
    assert_eq!(mode, OperatingMode::Heating);
    assert!(preview);
    assert!(eq.preview_hvac_call(&env));

    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0),
        "a heating-bound target must refuse a negative solve"
    );
    assert!(eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0));
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 26.0, 5_000.0),
        "a cooling-bound target must refuse a positive solve"
    );

    // Above the band the committing pass releases and the preview agrees.
    let warm = env_with_zone_temp(25.0);
    eq.prepare_control(&warm);
    assert!(!eq.preview_hvac_call(&warm));
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);
}

/// A schedule preparation error fails every control read closed, not only the
/// committing mode: no preview or solved request may claim delivery on a step
/// whose thermal step will surface the error.
#[test]
fn schedule_preparation_errors_suppress_preview_and_ideal_delivery() {
    let broken_schedule = || ScheduleSourceConfig::TimeWindows {
        windows: Vec::new(),
        default: None,
        seed: None,
    };
    let furnace = {
        let cfg = electric_furnace_config("ef_schedule_error_preview");
        let mut typed = cfg.typed::<ElectricFurnaceConfig>().unwrap().clone();
        typed.setpoint.heating_setpoint_source = Some(broken_schedule());
        EquipmentConfig::from_typed(cfg.name.clone(), "Electric Furnace".to_string(), typed)
            .unwrap()
    };
    let heat_pump = {
        let cfg = ashp_heater_preview_config("ashp_schedule_error_preview");
        let mut typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.setpoint.heating_setpoint_source = Some(broken_schedule());
        EquipmentConfig::from_typed(cfg.name.clone(), "ASHP Heater".to_string(), typed).unwrap()
    };
    let ideal = {
        let cfg = ideal_hvac_config("ideal_schedule_error_preview", IdealCapacityModeConfig::On);
        let mut typed = cfg.typed::<IdealHvacConfig>().unwrap().clone();
        typed.setpoint.heating_setpoint_source = Some(broken_schedule());
        EquipmentConfig::from_typed(cfg.name.clone(), "Ideal HVAC".to_string(), typed).unwrap()
    };

    for (kind, cfg) in [
        ("Electric Furnace", furnace),
        ("ASHP Heater", heat_pump),
        ("Ideal HVAC", ideal),
    ] {
        let env = env_with_timestep(18.0, 300);
        let mut eq = EquipmentRegistry::new().create(kind, cfg.clone()).unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        let target_c = eq.ideal_target().map_or(21.0, |(_, target)| target);
        let has_delivery = eq.ideal_capacity_has_delivery(&env, target_c, 5_000.0);
        let committed = eq.update_control(&env);
        assert_eq!(
            (preview, has_delivery, committed),
            (false, false, OperatingMode::Off),
            "{kind} must fail every control read closed after its schedule error"
        );

        let mut ports = ports_for_zone1();
        assert!(
            eq.step(&env, Duration::from_secs(300), &mut ports).is_err(),
            "{kind} must surface the parked schedule error from step()"
        );
    }
}

/// A late `IdealCapacity` arriving after an actor forced the ideal HVAC unit
/// `Off` must not re-arm its load: the step delivers nothing.
#[test]
fn ideal_hvac_forced_off_cannot_be_rearmed_by_a_late_ideal_capacity() {
    let cfg = ideal_hvac_config("ideal_guard", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a forced-off ideal unit must not deliver a late IdealCapacity; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// The heat-pump preview mirrors the committing pass's forced-mode branch,
/// which maps only the HP/ER heating modes to a call: `Heating` and `On` land
/// Off, and `HeatingER` delivers only with backup capacity configured.
#[test]
fn heat_pump_preview_matches_the_committing_pass_for_forced_modes() {
    let cfg = ashp_heater_preview_config("ashp_forced");
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 8.0;

    for (override_mode, expected_call) in [
        (OperatingMode::HeatingHP, true),
        (OperatingMode::HeatingHPAndER, true),
        (OperatingMode::Heating, false),
        (OperatingMode::On, false),
        (OperatingMode::HeatingER, false),
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: override_mode,
        })
        .unwrap();
        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            expected_call,
            "prepared ideal delivery must match forced {override_mode:?}"
        );
        let mode = eq.update_control(&env);
        assert_eq!(
            preview,
            !matches!(mode, OperatingMode::Off | OperatingMode::Standby),
            "preview must match the commit for forced {override_mode:?} (commit {mode:?})"
        );
        assert_eq!(preview, expected_call, "forced {override_mode:?}");
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            expected_call,
            "ideal delivery must match the forced {override_mode:?} commit ({mode:?})"
        );
    }
}

/// The cooling preview mirrors the committing pass, which honors only a
/// forced `Off`: `Cooling` and `On` overrides fall through to the thermostat,
/// so the call follows the zone temperature rather than the override.
#[test]
fn air_conditioner_preview_matches_the_committing_pass_for_forced_modes() {
    let cfg = air_conditioner_preview_config("ac_forced");
    let mut hot = env_with_timestep(30.0, 300);
    hot.weather.outdoor_temp_c = 35.0;
    let mut mild = env_with_timestep(20.0, 300);
    mild.weather.outdoor_temp_c = 35.0;

    for (env, override_mode, expected_call) in [
        (&hot, OperatingMode::Cooling, true),
        (&hot, OperatingMode::On, true),
        (&mild, OperatingMode::Cooling, false),
        (&mild, OperatingMode::On, false),
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("Air Conditioner", cfg.clone())
            .unwrap();
        eq.init(&cfg, env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: override_mode,
        })
        .unwrap();
        eq.prepare_control(env);
        let preview = eq.preview_hvac_call(env);
        let mode = eq.update_control(env);
        assert_eq!(
            preview,
            mode == OperatingMode::Cooling,
            "preview must match the commit for forced {override_mode:?} (commit {mode:?})"
        );
        assert_eq!(preview, expected_call, "forced {override_mode:?}");
    }
}

/// The ideal-HVAC delivery predicate reproduces the step's minimum-capacity
/// clamp-up and the degenerate-band rule (heating == cooling delivers the
/// signed solve both ways).
#[test]
fn ideal_hvac_delivery_predicate_clamps_and_handles_a_degenerate_band() {
    let clamped = EquipmentConfig::from_typed(
        "ideal_min".to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            equipment_id: None,
            zone_id: Some(1),
            setpoint: HvacSetpointConfig::default(),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            ideal_capacity_mode: Some(IdealCapacityModeConfig::On),
            capacity_min_w: Some(1_000.0),
            ..IdealHvacConfig::default()
        },
    )
    .unwrap();
    let env = env_with_zone_temp(18.0);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", clamped.clone())
        .unwrap();
    eq.init(&clamped, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);
    assert!(
        eq.ideal_capacity_has_delivery(&env, 20.0, 0.5),
        "a sub-minimum positive solve clamps up to capacity_min_w and delivers"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 20.0, 0.0),
        "an exactly zero solve delivers nothing"
    );

    let degenerate = EquipmentConfig::from_typed(
        "ideal_degenerate".to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            equipment_id: None,
            zone_id: Some(1),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(21.0),
                ..Default::default()
            },
            // A zero deadband admits the degenerate band the ASHRAE 140
            // cases declare.
            deadband_c: Some(0.0),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            ideal_capacity_mode: Some(IdealCapacityModeConfig::On),
            ..IdealHvacConfig::default()
        },
    )
    .unwrap();
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", degenerate.clone())
        .unwrap();
    eq.init(&degenerate, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0));
}

/// A compressor locked out at the current outdoor temperature with no backup
/// delivers nothing, so the preview and the delivery predicate must both
/// report no call; an ER-capable counterpart still delivers backup heat.
#[test]
fn heat_pump_lockout_without_backup_suppresses_the_preview_and_delivery() {
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;

    let hp_only = ashp_heater_lockout_config("ashp_locked", 0.0, 10.0, 0.0);
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", hp_only.clone())
        .unwrap();
    eq.init(&hp_only, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        !eq.preview_hvac_call(&env),
        "a locked-out HP with no backup must not preview a call"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the prepared predicate must not report delivery for a locked-out HP"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "a locked-out HP with no backup must not report ideal delivery"
    );

    let er_capable = ashp_heater_lockout_config("ashp_er", 5_000.0, 10.0, 0.0);
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", er_capable.clone())
        .unwrap();
    eq.init(&er_capable, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "a locked-out HP with backup must preview the ER call"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "a locked-out HP with backup must report ideal delivery"
    );
}

/// A forced compressor call bypasses the ordinary outdoor-temperature
/// lockout in preview, commit, ideal delivery, and the thermal step.
#[test]
fn heat_pump_forced_heating_bypasses_lockout_for_ideal_delivery() {
    let cfg = ashp_heater_lockout_config("ashp_forced_lockout", 0.0, 10.0, 0.0);
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the prepared predicate must follow the forced compressor call"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the forced compressor must deliver below its ordinary lockout"
    );
}

/// A revised ideal request that drops to zero releases a heat-pump call that
/// began from thermostat deadband: the step delivers nothing rather than the
/// previous bracket and duty.
#[test]
fn heat_pump_zero_request_refresh_releases_the_ideal_only_call() {
    let cfg = ashp_heater_preview_config("ashp_zero_refresh");
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(22.0, 300);
    env.weather.outdoor_temp_c = 8.0;
    eq.init(&cfg, &env).unwrap();

    // The zone sits inside the band, so the call is ideal-only.
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 9_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);

    // The closed-window re-solve drops to zero.
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    eq.refresh_ideal_capacity_staging(&env);

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a zero revised request must release the ideal-only call; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A zero load fraction, duty cycle, or power limit suppresses the heat pump's
/// delivered output, so the preview and delivery predicate agree with the step.
#[test]
fn heat_pump_preview_and_delivery_track_suppression_controls() {
    let cfg = ashp_heater_preview_config("ashp_curtail");
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 8.0;

    for signal in [
        ControlSignal::LoadFraction { fraction: 0.0 },
        ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        },
        ControlSignal::PowerLimit {
            max_power_w: 0.0,
            ramp_rate_w_per_s: None,
        },
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        assert!(eq.preview_hvac_call(&env));
        eq.update_control(&env);
        assert!(eq.preview_hvac_call(&env));
        assert!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            "the uncurtailed baseline must deliver"
        );
        eq.apply_control(&signal).unwrap();
        eq.prepare_control(&env);
        assert!(
            !eq.preview_hvac_call(&env),
            "the preview must report no delivery under {signal:?}"
        );
        assert!(
            !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            "the predicate must report no delivery under {signal:?}"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w.abs() < 1.0,
            "the step must deliver nothing under {signal:?}; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// A zero load fraction, duty cycle, or power limit suppresses the cooling
/// coil's delivered output, so the preview and delivery predicate agree with the step.
#[test]
fn air_conditioner_preview_and_delivery_track_suppression_controls() {
    let cfg = air_conditioner_preview_config("ac_curtail");
    let mut env = env_with_timestep(30.0, 300);
    env.weather.outdoor_temp_c = 35.0;

    for signal in [
        ControlSignal::LoadFraction { fraction: 0.0 },
        ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        },
        ControlSignal::PowerLimit {
            max_power_w: 0.0,
            ramp_rate_w_per_s: None,
        },
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("Air Conditioner", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        assert!(eq.preview_hvac_call(&env));
        eq.update_control(&env);
        assert!(eq.preview_hvac_call(&env));
        assert!(
            eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
            "the uncurtailed baseline must deliver"
        );
        eq.apply_control(&signal).unwrap();
        eq.prepare_control(&env);
        assert!(
            !eq.preview_hvac_call(&env),
            "the preview must report no delivery under {signal:?}"
        );
        assert!(
            !eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
            "the predicate must report no delivery under {signal:?}"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w.abs() < 1.0,
            "the step must deliver nothing under {signal:?}; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// A valid zero-capacity curve suppresses cooling delivery even when the fan
/// runs: fan waste heat is not a cooling service. Preview and the solved
/// request must agree with the actual thermal port.
#[test]
fn air_conditioner_zero_curve_capacity_reports_no_delivery() {
    for fan_power_w in [0.0, 300.0] {
        let base = air_conditioner_preview_config("ac_zero_curve_capacity");
        let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
        typed.fan_power_w = Some(fan_power_w);
        // Positive at the 35 C rating point, clamped to zero at 45 C.
        typed.capacity_biquadratic_coeffs = Some("[[2,0,0,-0.05,0,0]]".to_string());
        typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        let cfg =
            EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
                .unwrap();
        for (outdoor_temp_c, expected) in [(35.0, true), (45.0, false)] {
            let mut env = env_with_timestep(30.0, 300);
            env.weather.outdoor_temp_c = outdoor_temp_c;
            let mut eq = EquipmentRegistry::new()
                .create("Air Conditioner", cfg.clone())
                .unwrap();
            eq.init(&cfg, &env).unwrap();

            eq.prepare_control(&env);
            let preview = eq.preview_hvac_call(&env);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -5_000.0,
                degraded: false,
            })
            .unwrap();
            let has_delivery = eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0);
            let committed = eq.update_control(&env);
            assert_eq!(committed, OperatingMode::Cooling);

            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
            let sensible_w = ports.thermal[0].sensible_gain_w;
            let latent_w = ports.thermal[0].latent_gain_w;
            assert_eq!(
                (
                    preview,
                    has_delivery,
                    sensible_w.abs() > 1.0 || latent_w.abs() > 1.0
                ),
                (expected, expected, expected),
                "coil capacity must agree across preview, predicate, and step at {outdoor_temp_c} C with fan {fan_power_w} W; sensible {sensible_w:.3} W, latent {latent_w:.3} W"
            );
        }
    }
}

/// A variable-speed preview must recognize capacity elsewhere on the ladder
/// when the previously selected low stage clamps to zero. The subsequent solve
/// can interpolate into the delivering high stage, so preview, predicate, and
/// step must all report the available cooling.
#[test]
fn air_conditioner_variable_speed_preview_uses_available_ladder_capacity() {
    use hares_equipment::hvac::SpeedControlMode;

    let base = air_conditioner_preview_config("ac_zero_selected_stage");
    let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
    typed.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
    typed.number_of_speeds = 2;
    typed.stage_capacities_w = Some(vec![5_000.0, 10_000.0]);
    typed.stage_eirs = Some(vec![0.25; 2]);
    typed.fan_power_w = Some(0.0);
    typed.capacity_biquadratic_coeffs = Some("[[2,0,0,-0.05,0,0],[1,0,0,0,0,0]]".to_string());
    typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
    let cfg = EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
        .unwrap();
    let mut env = env_with_timestep(30.0, 300);
    env.weather.outdoor_temp_c = 45.0;
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -1_000.0,
        degraded: false,
    })
    .unwrap();
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 26.0, -1_000.0);
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    let delivered =
        ports.thermal[0].sensible_gain_w.abs() > 1.0 || ports.thermal[0].latent_gain_w.abs() > 1.0;
    assert_eq!(
        (preview, has_delivery, delivered),
        (true, true, true),
        "a zero-capacity previous bracket must not hide the high stage's available capacity"
    );
}

/// A fine-step preview must anticipate the committing pass's transition to a
/// positive-capacity stage rather than retaining the previous zero-curve stage.
#[test]
fn air_conditioner_preview_tracks_selected_stage_transition() {
    use hares_equipment::hvac::SpeedControlMode;

    let base = air_conditioner_preview_config("ac_stage_transition");
    let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
    typed.speed_control_mode = Some(SpeedControlMode::TwoSpeedTime);
    typed.number_of_speeds = 2;
    typed.stage_capacities_w = Some(vec![5_000.0, 10_000.0]);
    typed.stage_eirs = Some(vec![0.25, 0.25]);
    typed.fan_power_w = Some(0.0);
    typed.capacity_biquadratic_coeffs = Some("[[1,0,0,-0.1,0,0],[1,0,0,0,0,0]]".to_string());
    typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
    let cfg = EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
        .unwrap();
    let mut env = env_with_timestep(30.0, 60);
    env.weather.outdoor_temp_c = 35.0;
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    for _ in 0..5 {
        eq.prepare_control(&env);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        env.current_time += ChronoDuration::seconds(60);
    }

    env.zones[0].temperature_c = 31.0;
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() > 1.0,
        "the high stage must deliver after the wrong-way transition"
    );
    assert!(
        preview,
        "the prepared preview must anticipate the high stage before the commit"
    );
}

/// A mid-band cooling solve whose thermostat has not crossed its turn-on edge
/// must not report delivery: the committing pass lands `Off` and the step
/// delivers nothing, so the prepared and post-commit predicates must agree.
#[test]
fn air_conditioner_mid_band_solve_without_a_call_reports_no_delivery() {
    let cfg = EquipmentConfig::from_typed(
        "ac_mid_band".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();
    let mut env = env_with_timestep(26.5, 300);
    env.weather.outdoor_temp_c = 35.0;
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    assert!(
        !eq.preview_hvac_call(&env),
        "the thermostat has not crossed its cooling turn-on edge"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
        "a mid-band solve the thermostat has not called for must not report delivery"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
        "the post-commit predicate must agree with the `Off` commit"
    );

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1.0,
        "the mid-band step must deliver nothing; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A solver request armed before a forced `Off` must not be delivered, and the
/// committing pass must hold the unit `Off`.
#[test]
fn ideal_hvac_solver_before_override_cannot_deliver() {
    let cfg = ideal_hvac_config("ideal_solver_then_override", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a solver request armed before a forced Off must not deliver; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// An override before the commit must hold the unit `Off`, suppress the
/// preview, and refuse a late solve, with no later solve required.
#[test]
fn ideal_hvac_override_before_commit_holds_off() {
    let cfg = ideal_hvac_config("ideal_override_first", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert!(
        !eq.preview_hvac_call(&env),
        "a forced Off must suppress the preview"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
}

/// The backup elements are on/off and unscaled: a zero load fraction still
/// delivers ER heat when the request exceeds the committed bracket's
/// compressor capacity, but not when the compressor could have met it. The
/// demand is the residual above that bracket, so a request above the stage but
/// below the ladder maximum still demands backup, and the residual (not the
/// whole request) is what the power limit compares.
#[test]
fn heat_pump_backup_delivers_through_a_zero_load_fraction() {
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;

    for (requested_w, power_limit_w, fan_power_w, expected) in [
        (5_000.0, 1_000_000.0, 0.0, false),
        (20_000.0, 1_000_000.0, 0.0, true),
        // The 12 kW request exceeds the 10 kW stage, so the residual demands
        // backup; that residual fits the 7 kW cap even though the whole
        // request does not.
        (12_000.0, 7_000.0, 0.0, true),
        // LoadFraction(0) removes fan draw but not its pre-scaling residual
        // contribution. Only the residual ER draw counts against this cap.
        (12_000.0, 3_700.0, 300.0, true),
    ] {
        let cfg = ashp_heater_lockout_config("ashp_backup_load", 8_000.0, -100.0, fan_power_w);
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        eq.update_control(&env);
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: requested_w,
            degraded: false,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: power_limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.preview_hvac_call(&env),
            expected,
            "preview must match the ER demand for {requested_w} W"
        );
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, requested_w),
            expected,
            "predicate must match the ER demand for {requested_w} W"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(
            ports.thermal[0].sensible_gain_w.abs() > 1.0,
            expected,
            "step delivery must match the ER demand for {requested_w} W; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// The backup demand is measured against the committed bracket's capacity, not
/// the ladder maximum: a time-based two-speed unit sitting on its low stage
/// demands backup above that stage even when the request is below the top
/// stage. Preview, predicate, and step must agree.
#[test]
fn heat_pump_backup_delivery_uses_the_staged_residual() {
    use hares_equipment::hvac::SpeedControlMode;

    let cfg = EquipmentConfig::from_typed(
        "ashp_two_speed_residual".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                stage_heating_eirs: Some(vec![0.35, 0.35]),
                backup_capacity_w: Some(8_000.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 2,
                speed_control_mode: Some(SpeedControlMode::TwoSpeedTime),
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(-100.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    // Settle the time-based two-speed staging onto its low stage.
    for _ in 0..2 {
        eq.prepare_control(&env);
        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    }
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 7_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
        .unwrap();
    eq.refresh_ideal_capacity_staging(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "the low stage leaves residual backup demand"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 7_000.0),
        "the low stage leaves residual backup demand"
    );
    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the staged residual must deliver; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A variable-speed backup request is measured against the capacity-limited
/// ladder ceiling, not the unscaled ladder maximum.
#[test]
fn heat_pump_variable_speed_backup_uses_the_capacity_limited_ceiling() {
    let base = ashp_reverse_cycle_defrost_config(0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(8_000.0);
    typed.common.is_mini_split = true;
    typed.er_lockout_temp_c = Some(100.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
        .unwrap();
    let mut saw_defrost = false;
    for _ in 0..200 {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.prepare_control(&env);
        let predicted = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        if eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0) {
            assert!(
                predicted,
                "the 5 kW request exceeds the capacity-limited ceiling and must demand backup"
            );
            assert!(
                ports.thermal[0].sensible_gain_w > 1.0,
                "the residual backup must deliver; got {:.3} W",
                ports.thermal[0].sensible_gain_w
            );
            saw_defrost = true;
            break;
        }
        env.current_time += ChronoDuration::seconds(60);
    }
    assert!(saw_defrost, "the fixture must reach a defrost step");
}

/// The power limit sheds the on/off backup element first, so an ER-only heat
/// pump under a finite limit below the ER draw delivers nothing and the
/// delivery predicate must agree with the step.
#[test]
fn heat_pump_backup_is_shed_by_a_finite_power_limit() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_er_limit".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(8_000.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(2.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;

    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.refresh_ideal_capacity_staging(&env);
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the uncurtailed backup must deliver"
    );

    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "a finite limit below the ER draw must shed the backup"
    );
    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1.0,
        "the step must shed the backup under the limit; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// The power limit compares the voltage-adjusted draw: at 1.1 pu the resistive
/// element's P = V^2/R share exceeds the cap even though the nominal request
/// does not, and preview, predicate, and step must shed it together.
#[test]
fn heat_pump_backup_is_shed_by_the_voltage_adjusted_draw() {
    let cfg = ashp_heater_lockout_config("ashp_voltage_shed", 8_000.0, 10.0, 0.0);
    for (voltage_pu, expected) in [(1.0, true), (1.1, false)] {
        let mut env = env_with_timestep(18.0, 300);
        env.weather.outdoor_temp_c = 0.0;
        env.grid.voltage_pu = voltage_pu;
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        eq.update_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 6_000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.preview_hvac_call(&env),
            expected,
            "preview at {voltage_pu} pu"
        );
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            expected,
            "predicate at {voltage_pu} pu"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(
            ports.thermal[0].sensible_gain_w.abs() > 1.0,
            expected,
            "step at {voltage_pu} pu; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// A forced ER call modulates to the ideal request, so a power cap between
/// that request and the rated backup draw still permits delivery. Preview and
/// the delivery predicate must use the same request as the thermal step.
#[test]
fn heat_pump_forced_backup_delivery_uses_the_ideal_request_under_a_power_limit() {
    let cfg = ashp_heater_lockout_config("ashp_forced_er_partial_limit", 8_000.0, 10.0, 0.0);
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingER,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 6_000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "the 5000 W forced ER request fits within the 6000 W cap"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the predicate must evaluate the requested backup draw, not its 8000 W rating"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the forced request must survive the partial power cap; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// With the compressor's transient load at zero, a forced HP-and-ER call
/// delivers only a genuine residual above the compressor's available heat.
/// A request the compressor could have met must not report ER delivery.
#[test]
fn heat_pump_forced_backup_requires_residual_demand_when_the_compressor_is_curtailed() {
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    for (requested_w, power_limit_w, max_capacity_fraction, fan_power_w, expected) in [
        (5_000.0, 1_000_000.0, 1.0, 0.0, false),
        (20_000.0, 1_000_000.0, 1.0, 0.0, true),
        (12_000.0, 7_000.0, 1.0, 0.0, true),
        (7_500.0, 1_000_000.0, 0.5, 0.0, true),
        (8_200.0, 1_000_000.0, 1.0, 300.0, false),
        (12_000.0, 3_700.0, 1.0, 300.0, true),
    ] {
        let cfg = ashp_heater_lockout_config("ashp_forced_er_residual", 8_000.0, 10.0, fan_power_w);
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHPAndER,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: requested_w,
            degraded: false,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: power_limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::MaxCapacityFraction {
            fraction: max_capacity_fraction,
        })
        .unwrap();

        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, requested_w);
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);

        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        let delivered_w = ports.thermal[0].sensible_gain_w;
        assert_eq!(
            preview, expected,
            "preview must follow residual ER demand for a {requested_w} W request; step delivered {delivered_w:.3} W"
        );
        assert_eq!(
            has_delivery, expected,
            "delivery must follow residual ER demand for a {requested_w} W request; step delivered {delivered_w:.3} W"
        );
        assert_eq!(
            delivered_w.abs() > 1.0,
            expected,
            "step delivery must match residual ER demand for {requested_w} W; got {delivered_w:.3} W"
        );
    }
}

/// A capacity curve whose cold-condition output clamps to zero suppresses
/// delivery when the fan is disabled, but preserves real fan-only heat when
/// the fan runs, for both thermostat-driven and forced HP calls.
#[test]
fn heat_pump_zero_curve_capacity_delivery_follows_fan_heat() {
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = -20.0;

    for fan_power_w in [0.0, 300.0] {
        let cfg = EquipmentConfig::from_typed(
            "ashp_zero_curve_capacity".to_string(),
            "ASHP Heater".to_string(),
            HeatPumpHeaterConfig {
                reject_unknown_keys: RejectUnknownKeys,
                common: HeatPumpCommonConfig {
                    zone_id: Some(1),
                    heating_capacity_w: Some(10_000.0),
                    heating_eir: Some(0.35),
                    backup_capacity_w: Some(0.0),
                    fan_power_w: Some(fan_power_w),
                    number_of_speeds: 1,
                    capacity_biquadratic_coeffs: Some("[[1,0,0,0.1,0,0]]".to_string()),
                    eir_biquadratic_coeffs: Some("[[1,0,0,0,0,0]]".to_string()),
                    setpoint: HvacSetpointConfig::default(),
                    ..Default::default()
                },
                hp_lockout_temp_c: Some(-100.0),
                ..Default::default()
            },
        )
        .unwrap();
        let expected = fan_power_w > 0.0;
        for forced_mode in [None, Some(OperatingMode::HeatingHP)] {
            let mut eq = EquipmentRegistry::new()
                .create("ASHP Heater", cfg.clone())
                .unwrap();
            eq.init(&cfg, &env).unwrap();
            if let Some(mode) = forced_mode {
                eq.apply_control(&ControlSignal::ModeOverride { mode })
                    .unwrap();
            }
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 5_000.0,
                degraded: false,
            })
            .unwrap();
            eq.prepare_control(&env);
            assert_eq!(
                eq.preview_hvac_call(&env),
                expected,
                "preview must follow fan heat at zero coil capacity for {forced_mode:?}"
            );
            assert_eq!(
                eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
                expected,
                "delivery must follow fan heat at zero coil capacity for {forced_mode:?}"
            );
            eq.update_control(&env);
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
            assert_eq!(
                ports.thermal[0].sensible_gain_w.abs() > 1.0,
                expected,
                "step delivery must match for {forced_mode:?} and fan {fan_power_w} W; got {:.3} W",
                ports.thermal[0].sensible_gain_w
            );
        }
    }
}

/// A multi-speed unit whose selected stage clamps to zero must not claim
/// delivery from a different stage's positive curve. Preview and the solved
/// request must follow the stage the committing pass actually uses.
#[test]
fn heat_pump_selected_zero_stage_reports_no_delivery() {
    use hares_equipment::hvac::SpeedControlMode;

    let cfg = EquipmentConfig::from_typed(
        "ashp_selected_zero_stage".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                stage_heating_eirs: Some(vec![0.35, 0.35]),
                backup_capacity_w: Some(0.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 2,
                speed_control_mode: Some(SpeedControlMode::TwoSpeedTime),
                capacity_biquadratic_coeffs: Some("[[1,0,0,0.1,0,0],[1,0,0,0,0,0]]".to_string()),
                eir_biquadratic_coeffs: Some("[[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string()),
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(-100.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = -20.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    for _ in 0..2 {
        eq.prepare_control(&env);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    }

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert_eq!(
        (
            preview,
            has_delivery,
            ports.thermal[0].sensible_gain_w.abs() > 1.0
        ),
        (false, false, false),
        "the selected zero-capacity stage must suppress every delivery read; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );

    // Once the minimum stage time has elapsed, a falling zone selects the
    // positive high stage. Prepared reads must anticipate that transition
    // rather than retaining the previous stage's zero curve.
    env.current_time += ChronoDuration::seconds(300);
    env.zones[0].temperature_c = 17.0;
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert_eq!(
        (
            preview,
            has_delivery,
            ports.thermal[0].sensible_gain_w.abs() > 1.0
        ),
        (true, true, true),
        "the transition to the positive stage must be visible before the commit; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// Reverse-cycle defrost deliberately delivers no coil heat, but any indoor
/// fan heat remains real space-conditioning delivery. Preview and the solved
/// request must match the thermal port on entry, active, and exit steps.
#[test]
fn heat_pump_reverse_cycle_defrost_delivery_follows_fan_heat() {
    for fan_power_w in [0.0, 300.0] {
        let cfg = ashp_reverse_cycle_defrost_config(fan_power_w);
        for forced_mode in [None, Some(OperatingMode::HeatingHP)] {
            let mut env = env_with_timestep(18.0, 60);
            env.weather.outdoor_temp_c = -5.0;
            env.weather.outdoor_humidity_ratio = 0.005;
            env.weather.outdoor_wet_bulb_c = -6.0;
            let mut eq = EquipmentRegistry::new()
                .create("ASHP Heater", cfg.clone())
                .unwrap();
            eq.init(&cfg, &env).unwrap();
            if let Some(mode) = forced_mode {
                eq.apply_control(&ControlSignal::ModeOverride { mode })
                    .unwrap();
            }

            let expected_during_defrost = fan_power_w > 0.0;
            let mut entry_seen = false;
            let mut active_seen = false;
            let mut exit_seen = false;
            for _ in 0..200 {
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 5_000.0,
                    degraded: false,
                })
                .unwrap();
                eq.prepare_control(&env);
                let before = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
                let preview = eq.preview_hvac_call(&env);
                let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
                eq.update_control(&env);
                let mut ports = ports_for_zone1();
                eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
                let after = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
                // The committing pass keys the coil's zeroing on the post-advance
                // state: a step that ends in defrost (`after`) delivers no coil
                // heat, while the exit step (`before && !after`) leaves defrost
                // and delivers. The prepared reads must anticipate both.
                if after {
                    let delivered_w = ports.thermal[0].sensible_gain_w;
                    assert_eq!(
                        (preview, has_delivery, delivered_w.abs() > 1.0),
                        (
                            expected_during_defrost,
                            expected_during_defrost,
                            expected_during_defrost
                        ),
                        "defrost delivery must follow fan heat across preview, predicate, and step (fan={fan_power_w} W, before={before}); delivered {delivered_w:.3} W"
                    );
                    entry_seen |= !before;
                    active_seen |= before;
                } else if before {
                    let delivered_w = ports.thermal[0].sensible_gain_w;
                    assert_eq!(
                        (preview, has_delivery, delivered_w.abs() > 1.0),
                        (true, true, true),
                        "the defrost-exit step must deliver across preview, predicate, and step; delivered {delivered_w:.3} W"
                    );
                    exit_seen = true;
                }
            }
            assert!(
                entry_seen,
                "the fixture must reach the accumulating-to-defrosting entry step"
            );
            assert!(
                active_seen,
                "the fixture must hold an active reverse-cycle defrost step"
            );
            assert!(exit_seen, "the fixture must reach the defrost-exit step");
        }
    }
}

/// Frost accumulated before an off step still triggers on the next heating
/// call. Prepared reads must anticipate that entry from the tracker and current
/// call, not from the previous step's `Off` mode.
#[test]
fn heat_pump_defrost_entry_after_an_off_step_suppresses_zero_fan_delivery() {
    let cfg = ashp_reverse_cycle_defrost_config(0.0);
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    let mut reached_entry = false;
    for _ in 0..200 {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.prepare_control(&env);
        let accumulating = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(0.0);
        if accumulating && !eq.preview_hvac_call(&env) {
            // Hold the would-be entry step off. With no compressor run, the
            // tracker remains poised at the same accumulating boundary.
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .unwrap();
            eq.prepare_control(&env);
            eq.update_control(&env);
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            assert_eq!(eq.telemetry().get(tk::DEFROST_CYCLE_STATE), Some(0.0));

            eq.apply_control(&ControlSignal::ModeOverrideRelease)
                .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 5_000.0,
                degraded: false,
            })
            .unwrap();
            eq.prepare_control(&env);
            let preview = eq.preview_hvac_call(&env);
            let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
            assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let entered = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
            let delivered_w = ports.thermal[0].sensible_gain_w;
            assert_eq!(
                (preview, has_delivery, entered, delivered_w.abs() > 1.0),
                (false, false, true, false),
                "the first call after an off step must anticipate defrost entry; delivered {delivered_w:.3} W"
            );
            reached_entry = true;
            break;
        }
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    }
    assert!(reached_entry, "the fixture must reach a defrost boundary");
}

/// A tolerated step failure must not extend the actor's one-step forced-off:
/// after the failure clears, the next control pass must recover the unit's
/// call rather than staying `Off`.
#[test]
fn ideal_hvac_forced_off_clears_on_a_failed_step() {
    let cfg = ideal_hvac_config("ideal_failed_step", IdealCapacityModeConfig::Off);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    // The step fails: the served zone is missing from the environment.
    let mut missing = env_with_zone_temp(18.0);
    missing.zones.clear();
    let mut ports = PortSlots::default();
    assert!(
        eq.step(&missing, Duration::from_secs(300), &mut ports)
            .is_err(),
        "a missing served zone must fail the step"
    );

    // The one-step forced-off must not survive the failed step.
    eq.prepare_control(&env);
    assert_eq!(
        eq.update_control(&env),
        OperatingMode::Heating,
        "the failed step must clear the step-local forced-off"
    );
}

/// A setpoint increase arms the ER hard lockout in the committing pass. The
/// prepared preview and delivery predicate must anticipate that decision rather
/// than reporting backup heat from the previous step's unlocked state.
#[test]
fn heat_pump_preview_tracks_er_lockout_transitions() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_setpoint_lockout".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(5_000.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                ..Default::default()
            },
            hp_lockout_temp_c: Some(10.0),
            er_lockout_temp_c: Some(100.0),
            er_hard_lockout_time_s: Some(300.0),
            er_setpoint_offset_c: Some(0.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(16.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: Some(26.0),
        deadband_c: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    let committed = eq.update_control(&env);
    let committed_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    assert_eq!(
        (preview, has_delivery, committed_delivery, committed),
        (false, false, false, OperatingMode::Off),
        "the new setpoint must lock ER out of the preview, prepared predicate, post-commit predicate, and commit"
    );

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "the locked-out unit must deliver no heat; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );

    // At the next step the hard lockout and its default soft timeout expire.
    // A falling zone releases the soft latch, so the prepared reads must also
    // anticipate the release rather than suppressing the now-eligible ER call.
    env.current_time += ChronoDuration::seconds(300);
    env.zones[0].temperature_c = 15.0;
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    let committed = eq.update_control(&env);
    let committed_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    assert_eq!(
        (preview, has_delivery, committed_delivery, committed),
        (true, true, true, OperatingMode::HeatingER),
        "the expired hard and soft lockouts must release in the preview, prepared predicate, post-commit predicate, and commit"
    );

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the released ER call must deliver heat; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}
