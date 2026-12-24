//! HVAC equipment step correctness tests.
//!
//! Tests physics correctness against hand-calculated OCHRE reference values.
//! Where HARES intentionally uses better physics than OCHRE, divergences are
//! documented inline. Tests that require OCHRE output data files describe
//! the gap in the test comment.
//!
//! Reference: vendors/OCHRE/ochre/Equipment/HVAC.py

use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_equipment::{
    CentralAirConditionerConfig, DefrostConfig, DuctConfig, ElectricBaseboardConfig,
    EquipmentConfig, EquipmentRegistry, GasFurnaceConfig, HeatPumpCommonConfig,
    HeatPumpCoolerConfig, HeatPumpHeaterConfig, HvacSetpointConfig, IdealHvacConfig,
    RejectUnknownKeys,
};
use hares_types::{
    ControlSignal, EnvironmentState, FuelType, GridState, HumidityAccumulator, OperatingMode,
    PortSlots, ThermalAccumulator, ThermalCategory, WeatherState, ZoneId, ZoneState,
};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn make_env(zone_temp_c: f64, outdoor_temp_c: f64, _zone_wb_c: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: zone_temp_c,
            humidity_ratio: 0.010,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c,
            outdoor_humidity_ratio: 0.010,
            outdoor_wet_bulb_c: outdoor_temp_c - 3.0,
            outdoor_enthalpy_j_kg: 30_000.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 12.0,
            sky_temp_c: outdoor_temp_c - 8.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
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
        equipment_telemetry: std::collections::HashMap::new(),
        equipment_core: Default::default(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 7, 15, 14, 0, 0)
            .single()
            .expect("valid"),
        time_res: chrono::Duration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn make_env_at_minute(
    zone_temp_c: f64,
    outdoor_temp_c: f64,
    zone_wb_c: f64,
    minute: i64,
) -> EnvironmentState {
    let mut env = make_env(zone_temp_c, outdoor_temp_c, zone_wb_c);
    env.current_time += chrono::Duration::minutes(minute);
    env
}

fn make_env_two_zones(
    zone1_temp_c: f64,
    zone2_temp_c: f64,
    outdoor_temp_c: f64,
    zone1_wb_c: f64,
    _zone2_wb_c: f64,
) -> EnvironmentState {
    let mut env = make_env(zone1_temp_c, outdoor_temp_c, zone1_wb_c);
    env.zones.push(ZoneState {
        id: ZoneId(2),
        temperature_c: zone2_temp_c,
        humidity_ratio: 0.010,
        volume_m3: 200.0,
    });
    env
}

fn make_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    }
}

fn cfg(name: &str, class: &str, pairs: &[(&str, f64)]) -> EquipmentConfig {
    let get = |key: &str| -> Option<f64> { pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v) };

    match class {
        "Air Conditioner" => EquipmentConfig::from_typed(
            name.to_string(),
            class.to_string(),
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: get("zone_id").map(|v| v as u16),
                capacity_w: get("capacity_w").unwrap_or(10_000.0),
                eir: 0.33,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig {
                    cooling_setpoint_c: get("cooling_setpoint_c"),
                    heating_setpoint_c: get("heating_setpoint_c"),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                airflow_m3_s_per_w: None,
                fraction_load_served: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: get("startup_cd"),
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
        .unwrap(),
        "ASHP Heater" => EquipmentConfig::from_typed(
            name.to_string(),
            class.to_string(),
            HeatPumpHeaterConfig {
                reject_unknown_keys: RejectUnknownKeys,
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    equipment_id: None,
                    zone_id: get("zone_id").map(|v| v as u16),
                    heating_capacity_w: Some(8_000.0),
                    heating_eir: Some(3.412_141_633 / 9.0),
                    stage_heating_capacities_w: None,
                    stage_heating_eirs: None,
                    backup_fuel: None,
                    backup_capacity_w: get("backup_capacity_w"),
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
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: get("heating_setpoint_c"),
                        cooling_setpoint_c: get("cooling_setpoint_c"),
                        ..Default::default()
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
                heating_capacity_retention_fraction: None,
                heating_capacity_retention_temp_c: None,
                defrost: DefrostConfig::default(),
                crankcase_capacity_curve_coeffs: None,
                crankcase_heater_threshold_c: None,
                crankcase_heater_w: None,
            },
        )
        .unwrap(),
        "Ideal HVAC" => EquipmentConfig::from_typed(
            name.to_string(),
            class.to_string(),
            IdealHvacConfig {
                equipment_id: None,
                zone_id: get("zone_id").map(|v| v as u16),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: get("heating_setpoint_c"),
                    cooling_setpoint_c: get("cooling_setpoint_c"),
                    ..Default::default()
                },
                deadband_c: None,
                n_speeds: None,
                ideal_capacity_mode: None,
                heating_capacity_w: get("heating_capacity_w"),
                cooling_capacity_w: get("cooling_capacity_w"),
                shr: get("shr"),
                fraction_heating_load_served: None,
                fraction_cooling_load_served: None,
                rated_fan_power_w: get("rated_fan_power_w"),
                rated_eir: None,
                capacity_min_w: None,
                fuel_type: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
            },
        )
        .unwrap(),
        _ => panic!("unsupported class in hvac_parity cfg helper: {class}"),
    }
}

fn hp_cooler_cfg(
    name: &str,
    number_of_speeds: u8,
    is_mini_split: bool,
    stage_capacities_w: Option<Vec<f64>>,
    stage_eirs: Option<Vec<f64>>,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        if is_mini_split {
            "MSHP Cooler".to_string()
        } else {
            "ASHP Cooler".to_string()
        },
        HeatPumpCoolerConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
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
                stage_cooling_capacities_w: stage_capacities_w,
                stage_cooling_eirs: stage_eirs,
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds,
                is_mini_split,
                shr: Some(0.75),
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_c: Some(24.0),
                    ..Default::default()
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
            stage_shrs: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            min_oat_cooling_c: 10.0,
            crankcase_capacity_curve_coeffs: None,
        },
    )
    .unwrap()
}
// 1. Gas furnace: energy balance verification
//
// OCHRE reference (HVAC.py GasFurnace.calculate_power_and_heat):
//   capacity = rated * duty_cycle
//   fuel_input = capacity / AFUE
//   fan_kw = fan_power_w * duty_cycle / 1000
//
// Setup: capacity=15000 W, AFUE=0.80, fan=400 W, zone=19°C, setpoint=21°C.
// Expect: element runs at full duty → fuel_input=18750 W, fan=0.4 kW,
//         thermal_output=15400 W (gross heat + fan heat, DSE=1.0).
// ---------------------------------------------------------------------------
#[test]
fn gas_furnace_energy_balance() {
    const RATED_CAPACITY_W: f64 = 15_000.0;
    const FUEL_EFFICIENCY: f64 = 0.80;
    const FAN_POWER_W: f64 = 400.0;
    const EXPECTED_FAN_KW: f64 = FAN_POWER_W / 1_000.0;

    let cfg = EquipmentConfig::from_typed(
        "furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(1),
            afue: FUEL_EFFICIENCY,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: RATED_CAPACITY_W,
            number_of_speeds: 1,
            fan_power_w: Some(FAN_POWER_W),
            fan_power_w_per_m3_s: None,
            ducts: DuctConfig::default(),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", cfg.clone()).unwrap();
    let env = make_env(19.0, -5.0, 13.0);
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let fuel_w = ports.fuel.get(FuelType::Gas);
    let fan_kw = ports.electrical.net_active_w() / 1000.0;
    let thermal_w = ports.thermal[0].sensible_gain_w;

    // AFUE relationship: fuel = capacity / AFUE = 15000 / 0.80 = 18750 W
    let expected_fuel_w = RATED_CAPACITY_W / FUEL_EFFICIENCY;
    assert!(
        (fuel_w - expected_fuel_w).abs() < expected_fuel_w * 0.01,
        "fuel_input must equal capacity/AFUE={expected_fuel_w:.0} W ±1%; got {fuel_w:.1} W"
    );

    // Fan is electric-only: 400 W = 0.4 kW
    assert!(
        (fan_kw - EXPECTED_FAN_KW).abs() < 0.01,
        "fan electric must be {EXPECTED_FAN_KW:.1} kW ±10 W; got {fan_kw:.4} kW"
    );

    // Thermal output includes gross heating + fan heat (no duct losses configured).
    let expected_thermal_w = RATED_CAPACITY_W + FAN_POWER_W;
    assert!(
        (thermal_w - expected_thermal_w).abs() < 150.0,
        "thermal_output must be ~{expected_thermal_w:.0} W; got {thermal_w:.1} W"
    );

    // Effective COP here is delivered thermal (gross + fan heat) / fuel.
    let tel = eq.telemetry();
    let fuel_input_w = tel.get("fuel_input_w").expect("fuel_input_w must exist");
    let thermal_output_w = tel
        .get("thermal_output_w")
        .expect("thermal_output_w must exist");
    assert!(
        (thermal_output_w - thermal_w).abs() < 1.0,
        "telemetry thermal_output_w ({thermal_output_w:.1} W) must match thermal port ({thermal_w:.1} W)"
    );
    let gas_cop = thermal_output_w / fuel_input_w;
    let expected_effective_cop = expected_thermal_w / expected_fuel_w;
    assert!(
        (gas_cop - expected_effective_cop).abs() < 0.01,
        "effective furnace COP must be ~{expected_effective_cop:.4}; got {gas_cop:.4} \
         (thermal={thermal_output_w:.1} W, fuel={fuel_input_w:.1} W)"
    );
}

// ---------------------------------------------------------------------------
// 2. Gas furnace: fuel is independent of DSE
//
// OCHRE HVAC.py: fuel is computed from rated capacity regardless of duct losses.
// Only the delivered heat to the zone is reduced by DSE.
// ---------------------------------------------------------------------------
#[test]
fn gas_furnace_fuel_independent_of_duct_dse() {
    let make = |dse: f64| {
        let c = EquipmentConfig::from_typed(
            "furnace".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                equipment_id: None,
                zone_id: Some(1),
                afue: 0.80,
                fuel_type: FuelType::Gas,
                fraction_load_served: None,
                capacity_w: 10_000.0,
                number_of_speeds: 1,
                fan_power_w: Some(0.0),
                fan_power_w_per_m3_s: None,
                ducts: DuctConfig {
                    dse_heat: Some(dse),
                    ..DuctConfig::default()
                },
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                setpoint: HvacSetpointConfig::default(),
            },
        )
        .unwrap();
        let registry = EquipmentRegistry::new();
        let mut eq = registry.create("Gas Furnace", c.clone()).unwrap();
        let env = make_env(18.0, -5.0, 12.0);
        eq.init(&c, &env).unwrap();
        eq.update_control(&env);
        let mut ports = make_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let fuel_w = ports.fuel.get(FuelType::Gas);
        let thermal_w = ports.thermal[0].sensible_gain_w;
        (fuel_w, thermal_w)
    };

    let (fuel_perfect, thermal_perfect) = make(1.0);
    let (fuel_lossy, thermal_lossy) = make(0.80);

    // Fuel must be identical: both cases burn the same gas for the same capacity.
    assert!(
        (fuel_perfect - fuel_lossy).abs() < 1.0,
        "fuel_input must be DSE-independent: perfect={fuel_perfect:.1}, lossy={fuel_lossy:.1}"
    );

    // Thermal delivery IS reduced by DSE.
    assert!(
        thermal_lossy < thermal_perfect - 100.0,
        "thermal with DSE=0.80 ({thermal_lossy:.1} W) must be < perfect ({thermal_perfect:.1} W)"
    );

    // Exact ratio: thermal_lossy / thermal_perfect ≈ 0.80
    let actual_dse = thermal_lossy / thermal_perfect;
    assert!(
        (actual_dse - 0.80).abs() < 0.01,
        "effective DSE must be ~0.80; got {actual_dse:.4}"
    );
}

// ---------------------------------------------------------------------------
// 3. Electric baseboard: resistive COP = 1.0
//
// For electric resistance heating, every watt of electrical input becomes
// one watt of delivered heat. COP ≡ 1.0 by definition (no biquadratic curves).
// ---------------------------------------------------------------------------
#[test]
fn electric_baseboard_cop_is_unity() {
    let c = EquipmentConfig::from_typed(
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
    let mut eq = registry.create("Electric Baseboard", c.clone()).unwrap();
    let env = make_env(18.0, -5.0, 12.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let electric_w = ports.electrical.net_active_w();

    assert!(
        thermal_w > 0.0,
        "baseboard must deliver heat; got {thermal_w:.3} W"
    );
    assert!(
        electric_w > 0.0,
        "baseboard must draw electricity; got {electric_w:.3} W"
    );

    let cop = thermal_w / electric_w;
    // OCHRE uses space_fraction=1.0 by default → full heat delivered to zone.
    assert!(
        (cop - 1.0).abs() < 0.02,
        "electric baseboard COP must be ~1.0 (resistive); got {cop:.4} \
         (thermal={thermal_w:.1} W, electric={electric_w:.1} W)"
    );
}

// ---------------------------------------------------------------------------
// 4. ASHP heating: COP > 1.0 at AHRI H1 conditions (7°C outdoor)
//
// OCHRE HVAC.py: HeatPumpHeater.calculate_power_and_heat applies biquadratic
// capacity and EIR curves with clamping. At 7°C outdoor and reasonable EIR,
// COP should be well above 1.0.
//
// AHRI 210/240-2023: minimum heating COP at 47°F (8.3°C) is 2.0 for Tier 1.
// ---------------------------------------------------------------------------
#[test]
fn ashp_heating_cop_above_unity_at_ahri_h1() {
    let c = cfg(
        "ashp",
        "ASHP Heater",
        &[
            ("zone_id", 1.0),
            ("heating_setpoint_c", 21.0),
            ("cooling_setpoint_c", 27.0),
            ("backup_capacity_w", 0.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", c.clone()).unwrap();
    // AHRI H1 test point: 47°F (8.3°C) outdoor, 70°F (21.1°C) indoor
    let env = make_env(20.0, 7.0, 14.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let electric_w = ports.electrical.net_active_w();

    assert!(
        thermal_w > 0.0,
        "ASHP must deliver positive heat; got {thermal_w:.3} W"
    );
    assert!(
        electric_w > 0.0,
        "ASHP must draw electricity; got {electric_w:.3} W"
    );

    let cop = thermal_w / electric_w;
    // Telemetry COP should match the computed ratio within rounding
    let tel_cop = eq
        .telemetry()
        .get("cop")
        .expect("cop must exist in telemetry");

    assert!(
        cop > 2.0,
        "ASHP COP must exceed AHRI 210/240-2023 minimum of 2.0 at 7°C outdoor; \
         got port-derived COP={cop:.3}, telemetry COP={tel_cop:.3} \
         (thermal={thermal_w:.1} W, electric={electric_w:.1} W)"
    );
    assert!(
        cop < 6.0,
        "ASHP COP {cop:.3} unrealistically high (expected < 6.0 at 7°C)"
    );

    // Note: telemetry COP uses compressor-only power (AHRI/SEER convention),
    // while port-derived COP uses total electrical including fan. They legitimately
    // differ when fan power is non-negligible. Both are valid definitions; HARES
    // reports the AHRI convention in telemetry for consistency with rating databases.
    eprintln!(
        "[hvac_parity] h1_cop: port_cop={cop:.3}, telemetry_cop={tel_cop:.3} \
         (difference expected due to AHRI compressor-only convention)"
    );
}

// ---------------------------------------------------------------------------
// 5. ASHP heating: mode transitions with thermostat deadband
//
// OCHRE HVAC.py: thermostat uses a deadband; on transition is at
// (setpoint - deadband/2) for most modes. Tests that the unit is off
// when the zone is above setpoint+deadband and heating when below.
// ---------------------------------------------------------------------------
#[test]
fn ashp_thermostat_deadband_transitions() {
    let c = cfg(
        "ashp",
        "ASHP Heater",
        &[
            ("zone_id", 1.0),
            ("heating_setpoint_c", 21.0),
            ("cooling_setpoint_c", 27.0),
            ("backup_capacity_w", 0.0),
        ],
    );
    let registry = EquipmentRegistry::new();

    // Zone well below setpoint → must be in a heating mode (HP, ER, or combined)
    {
        let mut eq = registry.create("ASHP Heater", c.clone()).unwrap();
        let env = make_env(17.0, 5.0, 11.0);
        eq.init(&c, &env).unwrap();
        let mode = eq.update_control(&env);
        let is_heating = matches!(
            mode,
            OperatingMode::Heating
                | OperatingMode::HeatingHP
                | OperatingMode::HeatingER
                | OperatingMode::HeatingHPAndER
        );
        assert!(
            is_heating,
            "ASHP must demand heating when zone (17°C) is well below setpoint (21°C); got {mode:?}"
        );
    }

    // Zone well above setpoint → must be off (not any heating mode)
    {
        let mut eq = registry.create("ASHP Heater", c.clone()).unwrap();
        let env = make_env(24.0, 5.0, 18.0);
        eq.init(&c, &env).unwrap();
        let mode = eq.update_control(&env);
        let is_heating = matches!(
            mode,
            OperatingMode::Heating
                | OperatingMode::HeatingHP
                | OperatingMode::HeatingER
                | OperatingMode::HeatingHPAndER
        );
        assert!(
            !is_heating,
            "ASHP must NOT heat when zone (24°C) is well above setpoint (21°C); got {mode:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Air conditioner: sign conventions and SHR split
//
// OCHRE AirConditioner.calculate_power_and_heat:
//   total_cooling_w = capacity * duty_cycle
//   sensible_w = total_cooling_w * SHR  (negative sign → removes heat)
//   latent_w   = total_cooling_w * (1 - SHR)
//
// Setup: cooling setpoint=24°C, zone=28°C, outdoor=35°C → cooling demanded.
// Verify: thermal port is negative, electric draw is positive.
// ---------------------------------------------------------------------------
#[test]
fn air_conditioner_sign_convention_and_shr_split() {
    let c = cfg(
        "ac",
        "Air Conditioner",
        &[
            ("zone_id", 1.0),
            ("capacity_w", 10_000.0),
            ("heating_setpoint_c", 20.0),
            ("cooling_setpoint_c", 24.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", c.clone()).unwrap();
    // Hot summer day: zone above cooling setpoint, high outdoor temp
    let env = make_env(28.0, 35.0, 19.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let electric_w = ports.electrical.net_active_w() / 1000.0;

    // Cooling removes heat → thermal contribution must be negative
    assert!(
        thermal_w < -100.0,
        "AC must produce negative sensible thermal when cooling (zone=28°C > setpoint=24°C); \
         got {thermal_w:.3} W"
    );

    // Compressor draws positive electricity
    assert!(
        electric_w > 0.0,
        "AC must draw positive electricity when cooling; got {electric_w:.4} kW"
    );

    // COP for a cooling unit: coil_cooling / compressor_electric.
    // Port sensible includes fan heat offset, so use telemetry coil output.
    let coil_cooling_w = eq.telemetry().get("sensible_cooling_w").unwrap_or(0.0)
        + eq.telemetry().get("latent_cooling_w").unwrap_or(0.0);
    let compressor_w = eq.telemetry().get("compressor_kw").unwrap_or(0.0);
    let cooling_cop = coil_cooling_w / compressor_w.max(f64::MIN_POSITIVE);
    // EER ≥ 10 BTU/(Wh) corresponds to COP ≥ 2.93; SEER 14 minimum corresponds to COP ≈ 4.1.
    assert!(
        cooling_cop > 2.0 && cooling_cop < 8.0,
        "AC cooling COP must be in [2.0, 8.0] at rated conditions; got {cooling_cop:.3} \
         (coil={coil_cooling_w:.1} W, compressor={compressor_w:.4} W)"
    );
}

// ---------------------------------------------------------------------------
// 7. Air conditioner: setpoint override raises cooling threshold
//
// OCHRE HVAC.py: ThermalSetpoint signal updates the active cooling setpoint
// for the current control cycle.
// ---------------------------------------------------------------------------
#[test]
fn air_conditioner_setpoint_override() {
    let c = cfg(
        "ac",
        "Air Conditioner",
        &[
            ("zone_id", 1.0),
            ("capacity_w", 10_000.0),
            ("heating_setpoint_c", 20.0),
            ("cooling_setpoint_c", 24.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", c.clone()).unwrap();
    // Zone at 25°C -- just above original cooling setpoint (24°C)
    let env = make_env(25.0, 30.0, 18.0);
    eq.init(&c, &env).unwrap();

    // With original setpoint 24°C, zone at 25°C → cooling should be active
    let mode_before = eq.update_control(&env);
    assert_eq!(
        mode_before,
        OperatingMode::Cooling,
        "AC must cool at zone=25°C > setpoint=24°C"
    );

    // Raise cooling setpoint to 28°C -- zone at 25°C is now below setpoint
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: None,
        cooling_setpoint_c: Some(28.0),
        deadband_c: None,
    })
    .unwrap();

    let mode_after = eq.update_control(&env);
    assert_ne!(
        mode_after,
        OperatingMode::Cooling,
        "AC must stop cooling when setpoint raised to 28°C (zone=25°C < 28°C)"
    );
}

#[test]
fn ashp_cooler_two_speed_runtime_is_partial_under_solver_request() {
    let cfg = hp_cooler_cfg(
        "ashp-cooler",
        2,
        false,
        Some(vec![4_000.0, 8_000.0]),
        Some(vec![0.33, 0.33]),
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Cooler", cfg.clone()).unwrap();
    let env = make_env(24.1, 35.0, 18.0);
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -1_200.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let rtf = eq
        .telemetry()
        .get("runtime_fraction")
        .expect("runtime_fraction must exist");
    let electric_w = eq.telemetry().get("electric_kw").expect("electric_w");
    let sensible_w = ports.thermal[0].sensible_gain_w;

    assert!(
        rtf > 0.0 && rtf < 0.8,
        "two-speed ASHP cooler under a partial solver request must run at partial runtime, got rtf={rtf:.3}"
    );
    assert!(
        (sensible_w + 1_200.0).abs() < 1e-6,
        "two-speed ASHP cooler must deliver the -1200 W request, got sensible_w={sensible_w:.3} W"
    );
    assert!(
        electric_w > 0.0,
        "two-speed ASHP cooler must still draw power under partial runtime; got {electric_w:.4} kW"
    );
}

#[test]
fn minisplit_cooling_has_no_first_step_startup_penalty() {
    let cfg = hp_cooler_cfg("mshp-cooler", 1, true, None, None);
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("MSHP Cooler", cfg.clone()).unwrap();
    let env = make_env(24.2, 35.0, 18.0);
    eq.init(&cfg, &env).unwrap();

    let mut ports_first = make_ports();
    eq.update_control(&env);
    // The ideal path's delivery is this step's solved capacity (OCHRE
    // HVAC.py:424): drive the same capacity both steps so the run is the
    // capacity's, not the fallback's.
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -3_200.0,
        degraded: false,
    })
    .unwrap();
    eq.step(&env, Duration::from_secs(60), &mut ports_first)
        .unwrap();
    let kw_first = eq.telemetry().get("electric_kw").expect("electric_w");
    let rtf_first = eq
        .telemetry()
        .get("runtime_fraction")
        .expect("runtime_fraction");

    let mut ports_second = make_ports();
    eq.update_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -3_200.0,
        degraded: false,
    })
    .unwrap();
    eq.step(&env, Duration::from_secs(60), &mut ports_second)
        .unwrap();
    let kw_second = eq.telemetry().get("electric_kw").expect("electric_w");
    let rtf_second = eq
        .telemetry()
        .get("runtime_fraction")
        .expect("runtime_fraction");

    assert!(
        (kw_first - kw_second).abs() < 0.02,
        "variable-speed minisplit cooling should not ramp between first and second step; first={kw_first:.4} kW second={kw_second:.4} kW"
    );
    assert!(
        (rtf_first - rtf_second).abs() < 0.02,
        "variable-speed minisplit runtime should be stable across repeated near-setpoint steps; first={rtf_first:.3} second={rtf_second:.3}"
    );
}

#[test]
fn minisplit_cooling_stage_match_runs_continuously() {
    let cfg = hp_cooler_cfg(
        "mshp-stage-match",
        4,
        true,
        Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]),
        Some(vec![0.20, 0.25, 0.30, 0.35]),
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("MSHP Cooler", cfg.clone()).unwrap();
    let env = make_env(24.5, 35.0, 18.0);
    eq.init(&cfg, &env).unwrap();
    eq.update_control(&env);
    // The ideal path's delivery is this step's solved capacity (OCHRE
    // HVAC.py:424, h_desired should be equal to self.delivered_heat): the
    // full-capacity drive is the exact stage match the selection walks.
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -8_000.0,
        degraded: false,
    })
    .unwrap();

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let rtf = eq
        .telemetry()
        .get("runtime_fraction")
        .expect("runtime_fraction must exist");
    let electric_w = eq.telemetry().get("electric_kw").expect("electric_w");

    assert!(
        (rtf - 1.0).abs() < 1e-9,
        "an exact 4-speed mini-split stage match must run continuously, got rtf={rtf:.3}"
    );
    assert!(
        electric_w > 0.0,
        "variable-speed mini-split stage selection must still draw power, got {electric_w:.4} kW"
    );
}

// ---------------------------------------------------------------------------
// 8. ASHP defrost: OnDemand defrost engages at sub-freezing outdoor temp
//
// OCHRE HVAC.py ASHPHeater.update_capacity (lines ~1176-1231):
//   defrost_factor = 0.875 * (1 - defrost_time_fraction)
//   effective_capacity = rated_capacity * defrost_factor  (during defrost)
//
// HARES uses the EnergyPlus OnDemand humidity-based defrost model, which
// computes time_fraction from outdoor coil moisture accumulation. The model
// also applies extra_power_w from the defrost EIR modifier (DEFROST_EIR_TEMP_MODIFIER,
// a dimensionless 0.1528 scalar producing watts from watts -- NOT kW).
//
// This test verifies that defrost engages at 0°C (below max_oat_defrost_c),
// that the unit continues to deliver heat, and that the port-derived COP
// stays above 0.5 -- confirming the extra_power_w is correctly sized (~90-200 W
// of overhead for a 10 kW unit, not 1000× inflated).
// ---------------------------------------------------------------------------
#[test]
fn ashp_defrost_at_sub_freezing_outdoor_temp() {
    let c = cfg(
        "ashp",
        "ASHP Heater",
        &[
            ("zone_id", 1.0),
            ("heating_setpoint_c", 21.0),
            ("cooling_setpoint_c", 27.0),
            ("backup_capacity_w", 0.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", c.clone()).unwrap();
    // Outdoor at 0°C -- at the defrost activation threshold
    let env = make_env(18.0, 0.0, 12.0);
    eq.init(&c, &env).unwrap();

    // Run 30 minutes at sub-freezing to allow defrost logic to accumulate
    // Collect average thermal and electric across all steps since the discrete
    // defrost model produces zero thermal output during Defrosting steps.
    let mut total_thermal_w = 0.0_f64;
    let mut total_electric_kw = 0.0_f64;
    let n_steps = 30_usize;
    for _ in 0..n_steps {
        let mut ports = make_ports();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let tel = eq.telemetry();
        total_thermal_w += tel.get("thermal_output_w").unwrap_or(0.0);
        total_electric_kw += tel.get("electric_kw").unwrap_or(0.0);
    }

    let defrost_active = eq.telemetry().get("defrost_active").unwrap_or(0.0);
    let avg_thermal_w = total_thermal_w / n_steps as f64;
    let avg_electric_kw = total_electric_kw / n_steps as f64;

    eprintln!(
        "[hvac_parity] defrost_at_0C: defrost_active={defrost_active:.0}, \
         avg_thermal={avg_thermal_w:.1} W, avg_electric={avg_electric_kw:.4} kW"
    );

    // Defrost must be active at 0°C -- the OnDemand model triggers below max_oat_defrost_c
    // (typically 5°C), and 0°C is well within that range.
    assert!(
        defrost_active > 0.0,
        "ASHP defrost must be active at 0°C outdoor (below max_oat_defrost_c); \
         got defrost_active={defrost_active:.0}"
    );

    // The unit must deliver positive average heat and draw positive electricity
    // over the accumulation-defrost cycle. Individual Defrosting steps may have
    // zero thermal output (ReverseCycle), but the average over the cycle must be positive.
    assert!(
        avg_thermal_w > 0.0,
        "ASHP must deliver positive average thermal output at 0°C during defrost; \
         got avg {avg_thermal_w:.1} W"
    );
    assert!(
        avg_electric_kw > 0.0,
        "ASHP must draw positive electricity at 0°C; got avg {avg_electric_kw:.4} kW"
    );

    // Average COP must be physically plausible. The discrete model's Defrosting
    // steps have COP = 0 (no thermal output), but average COP over the full cycle
    // should be above 0.5.
    let cop = avg_thermal_w / avg_electric_kw;
    assert!(
        cop > 0.5,
        "ASHP average COP during defrost at 0°C must be > 0.5; \
         got COP={cop:.3} (avg_thermal={avg_thermal_w:.1} W, avg_electric={avg_electric_kw:.4} kW)"
    );
}

// ---------------------------------------------------------------------------
// 9. Furnace thermostat deadband: heating turns off above setpoint
//
// OCHRE HVAC.py Heater.update_external_control: unit stays on while zone is
// below (setpoint + deadband/2) and turns off when zone reaches setpoint.
// We verify the off→on and on→off transitions are sensible.
// ---------------------------------------------------------------------------
#[test]
fn furnace_thermostat_off_above_setpoint() {
    let c = EquipmentConfig::from_typed(
        "furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            ducts: DuctConfig::default(),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let registry = EquipmentRegistry::new();

    // 1. Zone well below setpoint → heating
    {
        let mut eq = registry.create("Gas Furnace", c.clone()).unwrap();
        let env = make_env(18.0, -5.0, 12.0);
        eq.init(&c, &env).unwrap();
        let mode = eq.update_control(&env);
        let mut ports = make_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            mode,
            OperatingMode::Heating,
            "must heat at 18°C with 21°C setpoint"
        );
        assert!(
            ports.fuel.get(FuelType::Gas) > 0.0,
            "gas must flow when heating at 18°C"
        );
    }

    // 2. Zone above setpoint → off
    {
        let mut eq = registry.create("Gas Furnace", c.clone()).unwrap();
        let env = make_env(23.0, -5.0, 17.0);
        eq.init(&c, &env).unwrap();
        let mode = eq.update_control(&env);
        let mut ports = make_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_ne!(
            mode,
            OperatingMode::Heating,
            "must not heat at 23°C with 21°C setpoint"
        );
        assert!(
            ports.fuel.get(FuelType::Gas) < 1e-6,
            "no gas when unit is off at 23°C"
        );
    }
}

fn make_ports_two_zones() -> PortSlots {
    PortSlots {
        thermal: vec![
            ThermalAccumulator::new(ZoneId(1)),
            ThermalAccumulator::new(ZoneId(2)),
        ],
        humidity: vec![
            HumidityAccumulator::new(ZoneId(1)),
            HumidityAccumulator::new(ZoneId(2)),
        ],
        ..PortSlots::default()
    }
}

#[derive(Debug, Clone, Copy)]
struct HvacStepSnapshot {
    mode: OperatingMode,
    electric_w: f64,
    sensible_w: f64,
    runtime_fraction: f64,
}

fn hvac_step_snapshot(
    eq: &mut dyn hares_equipment::Equipment,
    env: &EnvironmentState,
) -> HvacStepSnapshot {
    hvac_step_snapshot_with_signal(eq, env, None)
}

fn hvac_step_snapshot_with_signal(
    eq: &mut dyn hares_equipment::Equipment,
    env: &EnvironmentState,
    signal: Option<ControlSignal>,
) -> HvacStepSnapshot {
    if let Some(signal) = signal {
        eq.apply_control(&signal).unwrap();
    }
    let mode = eq.update_control(env);
    let mut ports = make_ports();
    eq.step(env, Duration::from_secs(60), &mut ports).unwrap();
    HvacStepSnapshot {
        mode,
        electric_w: ports.electrical.net_active_w(),
        sensible_w: ports.thermal[0].sensible_gain_w,
        runtime_fraction: eq.telemetry().get("runtime_fraction").unwrap_or(0.0),
    }
}

fn two_speed_ac_config() -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "two-speed-ac".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 8_000.0,
            eir: 0.33,
            shr: Some(0.75),
            number_of_speeds: 2,
            stage_capacities_w: Some(vec![4_000.0, 8_000.0]),
            stage_eirs: Some(vec![0.33, 0.33]),
            stage_shrs: Some(vec![0.75, 0.75]),
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                cooling_setpoint_c: Some(24.0),
                heating_setpoint_c: Some(20.0),
                ..Default::default()
            },
            hysteresis_c: Some(1.0),
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: Some(0.0),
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

// ---------------------------------------------------------------------------
// 10. Two-speed ASHP: heating at low outdoor temp falls back to backup
//
// OCHRE HVAC.py: when outdoor temp drops below hp_lockout_temp_c, the heat
// pump compressor is locked out and ER backup takes over.
// This tests that the equipment does not crash and produces positive thermal
// output even at extreme cold (-20°C), whether via HP or backup resistance.
// ---------------------------------------------------------------------------
#[test]
fn ashp_heating_at_extreme_cold() {
    let c = cfg(
        "ashp",
        "ASHP Heater",
        &[
            ("zone_id", 1.0),
            ("heating_setpoint_c", 21.0),
            ("cooling_setpoint_c", 27.0),
            ("backup_capacity_w", 5_000.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("ASHP Heater", c.clone()).unwrap();
    let env = make_env(15.0, -20.0, 9.0);
    eq.init(&c, &env).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let electric_w = ports.electrical.net_active_w() / 1000.0;

    // Either the HP or backup resistance must deliver positive heat
    assert!(
        thermal_w > 0.0,
        "ASHP (with backup) must deliver positive heat at -20°C; got {thermal_w:.3} W"
    );
    assert!(
        electric_w > 0.0,
        "ASHP (with backup) must draw electricity at -20°C; got {electric_w:.4} kW"
    );

    eprintln!(
        "[hvac_parity] extreme_cold: thermal={thermal_w:.1} W, electric={electric_w:.4} kW, \
         COP={:.3}",
        thermal_w / (electric_w * 1_000.0)
    );
}

// ---------------------------------------------------------------------------
// 11. AC deadband: zero output when zone is below cooling setpoint
//
// An AC is a one-way cooling device. When zone temp is below the cooling
// setpoint minus the deadband half-width, the thermostat is satisfied and
// the unit must be fully off.
//
// Setup: cooling_setpoint=24°C, zone=22°C, outdoor=20°C.
// Deadband default is ~1°C, so the lower edge is ~23.5°C; zone at 22°C is
// comfortably inside the satisfied region.
// Expected: mode != Cooling, thermal == 0.0 W, electric == 0.0 kW.
// ---------------------------------------------------------------------------
#[test]
fn ac_deadband_no_output_when_zone_below_cooling_setpoint() {
    let c = cfg(
        "ac",
        "Air Conditioner",
        &[
            ("zone_id", 1.0),
            ("capacity_w", 10_000.0),
            ("heating_setpoint_c", 20.0),
            ("cooling_setpoint_c", 24.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", c.clone()).unwrap();
    let env = make_env(22.0, 20.0, 15.0);
    eq.init(&c, &env).unwrap();
    let mode = eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let thermal_w = ports.thermal[0].sensible_gain_w;
    let electric_w = ports.electrical.net_active_w() / 1000.0;

    assert_ne!(
        mode,
        OperatingMode::Cooling,
        "AC must not be in Cooling mode when zone (22°C) is below setpoint (24°C); got {mode:?}"
    );
    assert!(
        thermal_w.abs() < 1.0,
        "AC must deliver zero thermal output when off; got {thermal_w:.4} W"
    );
    assert!(
        electric_w.abs() < 0.001,
        "AC must draw zero electricity when off; got {electric_w:.6} kW"
    );
}

// ---------------------------------------------------------------------------
// 12. ASHP COP drops when defrost activates
//
// Carnot COP degrades as outdoor temperature falls. For HARES with identity
// biquadratic curves ([1,0,0,0,0,0]), the compressor performance is identical
// at 15°C and 7°C. The observable COP drop occurs when the OnDemand defrost
// model activates below max_oat_defrost_c (default ~5°C). Defrost diverts
// compressor capacity and adds extra resistive power, lowering net COP.
//
// Expected:
//   COP at 7°C (no defrost) >= COP at 0°C (defrost active)
//   COP at 0°C > COP at -10°C (deeper defrost penalty)
//   All COPs positive (heat is delivered at all three outdoor temperatures)
// ---------------------------------------------------------------------------
#[test]
fn ashp_cop_drops_with_defrost() {
    let make_ashp_cop = |outdoor_c: f64| {
        let c = cfg(
            "ashp",
            "ASHP Heater",
            &[
                ("zone_id", 1.0),
                ("heating_setpoint_c", 21.0),
                ("cooling_setpoint_c", 27.0),
                ("backup_capacity_w", 0.0),
            ],
        );
        let registry = EquipmentRegistry::new();
        let mut eq = registry.create("ASHP Heater", c.clone()).unwrap();
        let env = make_env(19.0, outdoor_c, outdoor_c - 2.0);
        eq.init(&c, &env).unwrap();
        // Run 30 steps to allow defrost accumulation to reach steady state.
        // Collect average thermal/electric since discrete defrost has zero-thermal
        // Defrosting steps that would distort single-step COP.
        let mut total_thermal_w = 0.0_f64;
        let mut total_electric_kw = 0.0_f64;
        let n_steps = 30_usize;
        for _ in 0..n_steps {
            eq.update_control(&env);
            let mut ports = make_ports();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let tel = eq.telemetry();
            total_thermal_w += tel.get("thermal_output_w").unwrap_or(0.0);
            total_electric_kw += tel.get("electric_kw").unwrap_or(0.0);
        }
        let avg_thermal_w = total_thermal_w / n_steps as f64;
        let avg_electric_kw = total_electric_kw / n_steps as f64;
        let cop = avg_thermal_w / avg_electric_kw;
        (cop, avg_thermal_w, avg_electric_kw)
    };

    let (cop_7, thermal_7, elec_7) = make_ashp_cop(7.0);
    let (cop_0, thermal_0, elec_0) = make_ashp_cop(0.0);
    let (cop_m10, thermal_m10, elec_m10) = make_ashp_cop(-10.0);

    assert!(
        cop_7 > 0.0,
        "Average COP must be positive at 7°C; got {cop_7:.3}"
    );
    assert!(
        cop_0 > 0.0,
        "Average COP must be positive at 0°C; got {cop_0:.3}"
    );
    assert!(
        cop_m10 > 0.0,
        "Average COP must be positive at -10°C; got {cop_m10:.3}"
    );

    // At 0°C and -10°C defrost is active; at 7°C it is not.
    // Average COP with defrost must be lower than COP without defrost.
    assert!(
        cop_7 >= cop_0,
        "Average COP at 7°C ({cop_7:.3}) must be >= COP at 0°C ({cop_0:.3}) \
         (defrost active at 0°C; outdoor_temp < max_oat_defrost_c)"
    );
    assert!(
        cop_0 > cop_m10,
        "Average COP at 0°C ({cop_0:.3}) must exceed COP at -10°C ({cop_m10:.3}) \
         (deeper defrost penalty at -10°C)"
    );

    eprintln!(
        "[hvac_parity] ashp_cop_vs_outdoor: \
         7°C: cop={cop_7:.3} (thermal={thermal_7:.1} W, elec={elec_7:.4} kW) | \
         0°C: cop={cop_0:.3} (thermal={thermal_0:.1} W, elec={elec_0:.4} kW) | \
         -10°C: cop={cop_m10:.3} (thermal={thermal_m10:.1} W, elec={elec_m10:.4} kW)"
    );
}

// ---------------------------------------------------------------------------
// Coil-level telemetry keys: AirConditioner must expose coil_sensible_cooling_w
// and fan_heat_w so diagnostics can distinguish gross coil output from fan
// waste heat. sensible_cooling_w (post-DSE) ≠ coil_sensible_cooling_w (pre-DSE)
// when duct losses exist.
// ---------------------------------------------------------------------------
#[test]
fn ac_coil_sensible_and_fan_heat_telemetry_present() {
    let c = cfg(
        "ac",
        "Air Conditioner",
        &[
            ("zone_id", 1.0),
            ("capacity_w", 8_000.0),
            ("cooling_setpoint_c", 24.0),
            ("heating_setpoint_c", 18.0),
            ("startup_cd", 0.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", c.clone()).unwrap();
    let env = make_env(28.0, 35.0, 19.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();

    // These keys must exist; the lookups below fail loudly when one is absent.
    let coil_sens = tel
        .get("coil_sensible_cooling_w")
        .expect("coil_sensible_cooling_w telemetry key missing from AirConditioner");
    let fan_heat = tel
        .get("fan_heat_w")
        .expect("fan_heat_w telemetry key missing from AirConditioner");

    // Invariant 1: sensible_cooling_w == coil_sensible_cooling_w * duct_dse.
    // Default test config has no duct loss → dse == 1.0 → they should be equal.
    let sens_net = tel.get("sensible_cooling_w").expect("sensible_cooling_w");
    assert!(
        (coil_sens - sens_net).abs() < 1.0,
        "With dse=1.0: coil_sensible_cooling_w ({coil_sens:.2} W) should equal \
         sensible_cooling_w ({sens_net:.2} W)"
    );

    // Invariant 2: fan heat is positive (it adds heat to the zone).
    assert!(
        fan_heat >= 0.0,
        "fan_heat_w must be non-negative; got {fan_heat:.2} W"
    );

    // Invariant 3: coil_sensible * dse + fan_heat == |HvacCooling port| (dse=1 here).
    let port_cooling = ports.thermal[0].sensible_for_category(ThermalCategory::HvacCooling);
    let expected_port = -(coil_sens - fan_heat); // port is negative
    assert!(
        (port_cooling - expected_port).abs() < 1.0,
        "HvacCooling port ({port_cooling:.2} W) should equal \
         -(coil_sens - fan_heat) = {expected_port:.2} W"
    );
}

// ---------------------------------------------------------------------------
// IdealHvac coil-level telemetry: coil_sensible_cooling_w and fan_heat_w
// must be exposed separately so diagnostics can distinguish gross coil
// output from fan waste heat during cooling.
// ---------------------------------------------------------------------------
#[test]
fn ideal_hvac_coil_sensible_and_fan_heat_telemetry_present() {
    let c = cfg(
        "ideal",
        "Ideal HVAC",
        &[
            ("zone_id", 1.0),
            ("heating_capacity_w", 10_000.0),
            ("cooling_capacity_w", 8_000.0),
            ("cooling_setpoint_c", 24.0),
            ("heating_setpoint_c", 18.0),
            ("rated_fan_power_w", 200.0),
            ("shr", 0.75),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Ideal HVAC", c.clone()).unwrap();
    let env = make_env(28.0, 35.0, 19.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();

    let coil_sens = tel
        .get("coil_sensible_cooling_w")
        .expect("coil_sensible_cooling_w telemetry key missing from IdealHvac");
    let fan_heat = tel
        .get("fan_heat_w")
        .expect("fan_heat_w telemetry key missing from IdealHvac");

    // IdealHvac has no duct (dse=1). With shr=0.75:
    // coil_sensible_cooling_w = (capacity_w * shr).abs() (positive magnitude).
    // fan_heat_w is positive.
    // Port HvacCooling sensible = -coil_sensible + fan_heat (negative, cooling offsets fan heat).
    assert!(
        coil_sens > 0.0,
        "coil_sensible_cooling_w must be a positive magnitude during cooling; got {coil_sens:.2} W"
    );
    assert!(
        fan_heat > 0.0,
        "fan_heat_w must be positive during cooling; got {fan_heat:.2} W"
    );

    // Invariant: port HvacCooling == -coil_sensible + fan_heat
    let port_cooling = ports.thermal[0].sensible_for_category(ThermalCategory::HvacCooling);
    let expected_port = -coil_sens + fan_heat;
    assert!(
        (port_cooling - expected_port).abs() < 1.0,
        "HvacCooling port ({port_cooling:.2} W) should equal \
         -coil_sensible + fan_heat = {expected_port:.2} W"
    );
}

// ---------------------------------------------------------------------------
// 13. AC first law: sensible + latent = total cooling
//
// When an AC dehumidifies air, total heat removed equals sensible heat
// removed plus latent heat of condensation. This is a direct consequence
// of the first law applied to the moist-air coil model.
//
// Setup: zone=28°C, outdoor=35°C, wet_bulb=19°C → cooling active.
// Expected:
//   sensible_cooling_w + latent_cooling_w ≈ |sensible_gain_w| + |latent_gain_w|
//   Both components negative in the port (heat removed from zone).
//   Tolerance: 1.0 W (floating-point rounding in DSE application).
// ---------------------------------------------------------------------------
#[test]
fn ac_sensible_plus_latent_equals_total() {
    let c = cfg(
        "ac",
        "Air Conditioner",
        &[
            ("zone_id", 1.0),
            ("capacity_w", 10_000.0),
            ("heating_setpoint_c", 20.0),
            ("cooling_setpoint_c", 24.0),
            // Disable startup ramp so first-step output reflects full capacity.
            ("startup_cd", 0.0),
        ],
    );
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Air Conditioner", c.clone()).unwrap();
    let env = make_env(28.0, 35.0, 19.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let sensible_port_w = ports.thermal[0].sensible_gain_w;
    let latent_port_w = ports.thermal[0].latent_gain_w;

    // Ports accumulate cooling as negative values (heat removed from zone).
    assert!(
        sensible_port_w < -100.0,
        "sensible_gain_w must be negative (heat removed); got {sensible_port_w:.3} W"
    );
    assert!(
        latent_port_w <= 0.0,
        "latent_gain_w must be <= 0 (moisture removed); got {latent_port_w:.3} W"
    );

    // Fan heat partially offsets cooling at the port level:
    // port_sensible = -(sensible_cooling - fan_heat)
    let fan_heat_w = eq.telemetry().get("fan_kw").unwrap_or(0.0);
    let total_port_w = sensible_port_w.abs() + latent_port_w.abs();

    // Telemetry reports pre-fan-offset cooling (coil output only).
    let sens_tel = eq
        .telemetry()
        .get("sensible_cooling_w")
        .expect("sensible_cooling_w");
    let lat_tel = eq
        .telemetry()
        .get("latent_cooling_w")
        .expect("latent_cooling_w");

    // First law: coil cooling - fan heat = net port cooling
    let net_cooling_tel = sens_tel + lat_tel - fan_heat_w;
    assert!(
        (net_cooling_tel - total_port_w).abs() < 1.0,
        "coil_total ({:.3} W) - fan_heat ({fan_heat_w:.3} W) = net {net_cooling_tel:.3} W \
         must equal port total {total_port_w:.3} W (tolerance 1.0 W)",
        sens_tel + lat_tel,
    );
}

// ---------------------------------------------------------------------------
// 14. Gas furnace first law: thermal output < fuel input
//
// For any combustion device with AFUE < 1.0, delivered thermal energy must
// be strictly less than the chemical energy consumed. The ratio equals AFUE.
//
// Setup: capacity=15000 W, AFUE=0.80, fan_power=0 W, zone=18°C → heating.
// Expected:
//   thermal_output_w < fuel_input_w (first law, AFUE < 1.0)
//   thermal_output_w / fuel_input_w ≈ 0.80 within 1%
//   thermal_output_w > 0 (heating is active)
// ---------------------------------------------------------------------------
#[test]
fn gas_furnace_first_law_thermal_less_than_fuel() {
    let c = EquipmentConfig::from_typed(
        "furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 15_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            ducts: DuctConfig::default(),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", c.clone()).unwrap();
    let env = make_env(18.0, -5.0, 12.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let tel = eq.telemetry();
    let thermal_w = tel.get("thermal_output_w").expect("thermal_output_w");
    let fuel_w = tel.get("fuel_input_w").expect("fuel_input_w");

    assert!(
        thermal_w > 0.0,
        "furnace must deliver positive heat at 18°C; got {thermal_w:.1} W"
    );
    assert!(
        thermal_w < fuel_w,
        "first law: thermal_output ({thermal_w:.1} W) must be < fuel_input ({fuel_w:.1} W)"
    );

    // AFUE = thermal / fuel. Hand calculation: 15000 / (15000 / 0.80) = 0.80.
    let effective_afue = thermal_w / fuel_w;
    assert!(
        (effective_afue - 0.80).abs() < 0.01,
        "effective AFUE must be ~0.80; got {effective_afue:.4} \
         (thermal={thermal_w:.1} W, fuel={fuel_w:.1} W)"
    );
}

// ---------------------------------------------------------------------------
// 15. Gas furnace explicit-DSE outdoor discard
//
// An explicit DSE override delivers its served fraction to the conditioned
// zone and discards the remainder outdoors, even when a duct zone is modeled.
// This exercises config parsing, zone_heat_fractions initialisation, and
// write_zone_thermal_contributions at step time.
//
// Setup: capacity=10000 W, DSE=0.80, duct_zone_id=2, fan_power=0 W.
// Expected (tolerance 10 W for floating-point):
//   zone_1_thermal ≈ 8000 W
//   zone_2_thermal = 0 W
//   zone_1 + zone_2 ≈ 8000 W
// ---------------------------------------------------------------------------
#[test]
fn gas_furnace_explicit_dse_discards_loss_outdoors() {
    let c = EquipmentConfig::from_typed(
        "furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            ducts: DuctConfig {
                dse_heat: Some(0.80),
                duct_zone_id: Some(2),
                ..DuctConfig::default()
            },
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", c.clone()).unwrap();
    let env = make_env(18.0, -5.0, 12.0);
    eq.init(&c, &env).unwrap();
    eq.update_control(&env);

    let mut ports = make_ports_two_zones();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let zone1_w = ports.thermal[0].sensible_gain_w;
    let zone2_w = ports.thermal[1].sensible_gain_w;
    let total_w = zone1_w + zone2_w;

    // zone_1 = 10000 * 0.80 = 8000 W
    assert!(
        (zone1_w - 8_000.0).abs() < 10.0,
        "conditioned zone must receive capacity * DSE = 8000 W; got {zone1_w:.2} W"
    );
    // The explicit override discards its loss outdoors, not into the modeled zone.
    assert_eq!(
        zone2_w, 0.0,
        "the modeled duct zone must receive no explicit-DSE loss; got {zone2_w:.2} W"
    );
    assert!(
        (total_w - 8_000.0).abs() < 10.0,
        "only the served 80% remains: zone1 + zone2 = 8000 W; \
         got zone1={zone1_w:.2} W + zone2={zone2_w:.2} W = {total_w:.2} W"
    );
}

// ---------------------------------------------------------------------------
// Non-zone-1 conditioned zone heat routing: furnace with zone_id=2, no duct
// zone must deliver 100% of its sensible output to ZoneId(2) and zero to
// ZoneId(1). This is the simulation-level counterpart to the config-layer
// test `resolve_hvac_propagates_zone_id_for_conditioned_zone_at_index_1`
// in crates/hares-input/src/hpxml/resolve_hvac.rs.
//
// Setup: capacity=10000 W, zone_id=2, no DSE/duct_zone_id, fan_power=0 W.
// Expected: ZoneId(1)=0 W, ZoneId(2)=10000 W.
// ---------------------------------------------------------------------------
#[test]
fn gas_furnace_zone_2_routes_heat_to_zone_2_not_zone_1() {
    let c = EquipmentConfig::from_typed(
        "furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(2),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            ducts: DuctConfig::default(),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();

    let registry = EquipmentRegistry::new();
    let mut eq = registry.create("Gas Furnace", c.clone()).unwrap();

    // Zone 2 at 18°C is below the 20°C default heating setpoint → furnace on.
    let env = make_env_two_zones(20.0, 18.0, -5.0, 15.0, 12.0);
    eq.init(&c, &env).unwrap();
    let mode = eq.update_control(&env);
    assert_eq!(
        mode,
        OperatingMode::Heating,
        "furnace must enter Heating mode when zone 2 (18°C) is below 20°C setpoint"
    );

    let mut ports = make_ports_two_zones();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let zone1_w = ports.thermal[0].sensible_gain_w;
    let zone2_w = ports.thermal[1].sensible_gain_w;

    assert!(
        zone1_w.abs() < 1.0,
        "furnace with zone_id=2 must not deliver heat to ZoneId(1); got {zone1_w:.2} W"
    );
    assert!(
        zone2_w > 0.0,
        "furnace with zone_id=2 must deliver heat to ZoneId(2); got {zone2_w:.2} W"
    );
    assert!(
        (zone2_w - 10_000.0).abs() < 10.0,
        "furnace with zone_id=2 must deliver full capacity to ZoneId(2): 10000 W; \
         got {zone2_w:.2} W"
    );
}

// ---------------------------------------------------------------------------
// 16. Default asymmetric deadband matches documented turn-on / turn-off edges
//
// OCHRE-style thermostat thresholds (deadband_offset = 0.2, hysteresis = 1.0 C):
//   Heating turn_on  = setpoint - 0.8 C
//   Heating turn_off = setpoint + 0.2 C
//   Cooling turn_on  = setpoint + 0.8 C
//   Cooling turn_off = setpoint - 0.2 C
//
// This regression checks both the activation edge and the hysteresis hold region
// through the public Equipment API for a heater and a cooler.
// ---------------------------------------------------------------------------
#[test]
fn hvac_default_deadband_matrix_matches_ochre_thresholds() {
    let registry = EquipmentRegistry::new();

    let furnace_cfg = EquipmentConfig::from_typed(
        "furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            ducts: DuctConfig::default(),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let mut furnace = registry.create("Gas Furnace", furnace_cfg.clone()).unwrap();
    furnace
        .init(&furnace_cfg, &make_env_at_minute(19.0, 0.0, 13.0, 0))
        .unwrap();
    furnace
        .apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        })
        .unwrap();

    let heating_on = hvac_step_snapshot(furnace.as_mut(), &make_env_at_minute(20.15, 0.0, 13.0, 0));
    let heating_hold =
        hvac_step_snapshot(furnace.as_mut(), &make_env_at_minute(21.15, 0.0, 13.0, 1));
    let heating_off =
        hvac_step_snapshot(furnace.as_mut(), &make_env_at_minute(21.25, 0.0, 13.0, 2));

    assert_eq!(
        heating_on.mode,
        OperatingMode::Heating,
        "heating must engage below 21.0-0.8=20.2 C; got {:?}",
        heating_on.mode
    );
    assert_eq!(
        heating_hold.mode,
        OperatingMode::Heating,
        "heating must stay latched below 21.0+0.2=21.2 C; got {:?}",
        heating_hold.mode
    );
    assert_ne!(
        heating_off.mode,
        OperatingMode::Heating,
        "heating must release above 21.0+0.2=21.2 C; got {:?}",
        heating_off.mode
    );

    let ac_cfg = cfg(
        "ac",
        "Air Conditioner",
        &[
            ("zone_id", 1.0),
            ("capacity_w", 10_000.0),
            ("heating_setpoint_c", 20.0),
            ("cooling_setpoint_c", 24.0),
        ],
    );
    let mut ac = registry.create("Air Conditioner", ac_cfg.clone()).unwrap();
    ac.init(&ac_cfg, &make_env_at_minute(25.0, 32.0, 18.0, 0))
        .unwrap();

    let cooling_on = hvac_step_snapshot(ac.as_mut(), &make_env_at_minute(24.85, 32.0, 18.0, 0));
    let cooling_hold = hvac_step_snapshot(ac.as_mut(), &make_env_at_minute(23.85, 32.0, 18.0, 1));
    let cooling_off = hvac_step_snapshot(ac.as_mut(), &make_env_at_minute(23.75, 32.0, 18.0, 2));

    assert_eq!(
        cooling_on.mode,
        OperatingMode::Cooling,
        "cooling must engage above 24.0+0.8=24.8 C; got {:?}",
        cooling_on.mode
    );
    assert_eq!(
        cooling_hold.mode,
        OperatingMode::Cooling,
        "cooling must stay latched above 24.0-0.2=23.8 C; got {:?}",
        cooling_hold.mode
    );
    assert_ne!(
        cooling_off.mode,
        OperatingMode::Cooling,
        "cooling must release below 24.0-0.2=23.8 C; got {:?}",
        cooling_off.mode
    );
}

// ---------------------------------------------------------------------------
// 17. Two-speed setpoint control drops from high stage to low-stage cycling
//
// After sustained high-load operation selects the high stage, a partial solver
// request must reselect the low-stage cycling point. The metered runtime is
// that request's PLR divided by the low stage's PLF, not a thermostat-band duty.
// ---------------------------------------------------------------------------
#[test]
fn two_speed_ac_setpoint_matrix_transitions_from_high_to_low_stage() {
    let registry = EquipmentRegistry::new();
    let cfg = two_speed_ac_config();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    eq.init(&cfg, &make_env_at_minute(27.0, 35.0, 20.0, 0))
        .unwrap();

    let mut high = None;
    for minute in 0..=5 {
        high = Some(hvac_step_snapshot(
            eq.as_mut(),
            &make_env_at_minute(27.0, 35.0, 20.0, minute),
        ));
    }
    let high = high.expect("high-stage snapshot after dwell");

    let mut low = None;
    for minute in 6..=11 {
        // The solver's partial request drives the stage-0 cycling point.
        low = Some(hvac_step_snapshot_with_signal(
            eq.as_mut(),
            &make_env_at_minute(24.4, 35.0, 18.0, minute),
            Some(ControlSignal::IdealCapacity {
                capacity_w: -1_500.0,
                degraded: false,
            }),
        ));
    }
    let low = low.expect("low-stage snapshot under partial solver requests");

    assert_eq!(high.mode, OperatingMode::Cooling);
    assert_eq!(
        low.mode,
        OperatingMode::Cooling,
        "cooling call should persist inside the hysteresis hold region"
    );
    assert!(
        (high.runtime_fraction - 1.0).abs() < 1e-9,
        "high-load two-speed call should run full runtime fraction; got {}",
        high.runtime_fraction
    );
    // The -1500 W partial request cycles Stage 0 below its reachable
    // delivery; the step's RTF is its metered PLR divided by the PLF curve.
    let plr = eq
        .telemetry()
        .get("part_load_ratio")
        .expect("part_load_ratio must exist");
    let plf = eq
        .telemetry()
        .get("part_load_factor")
        .expect("part_load_factor must exist");
    assert!(
        plr > 0.0 && plr < 1.0,
        "the partial request should give Stage 0 a fractional PLR, got {plr}"
    );
    assert!(
        (low.runtime_fraction - (plr / plf).clamp(0.0, 1.0)).abs() < 1e-9,
        "cycling RTF must equal PLR / PLF: rtf={} plr={plr} plf={plf}",
        low.runtime_fraction
    );
    assert!(
        (low.sensible_w + 1_500.0).abs() < 1e-6,
        "the low-stage step must close on the -1500 W solver request, got {} W",
        low.sensible_w
    );
    assert!(
        low.electric_w < high.electric_w,
        "falling back to low stage must reduce electric draw: high={} kW low={} kW",
        high.electric_w,
        low.electric_w
    );
    assert!(
        low.sensible_w.abs() < high.sensible_w.abs(),
        "low-stage cycling must remove less sensible heat: high={} W low={} W",
        high.sensible_w,
        low.sensible_w
    );
}

// ---------------------------------------------------------------------------
// 18. Two-speed setpoint staging honors the 300 s dwell before escalating
//
// The typed two-speed AC defaults to setpoint-based staging with a 300 s
// minimum time per speed. Under sustained high load it should stay at low
// stage for the first five 1-minute steps, then escalate to high stage once
// the dwell has elapsed.
// ---------------------------------------------------------------------------
#[test]
fn two_speed_ac_stage_lockout_holds_low_speed_until_dwell_elapses() {
    let registry = EquipmentRegistry::new();
    let cfg = two_speed_ac_config();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    eq.init(&cfg, &make_env_at_minute(27.0, 35.0, 20.0, 0))
        .unwrap();

    let mut snapshots = Vec::new();
    for minute in 0..=5 {
        snapshots.push(hvac_step_snapshot(
            eq.as_mut(),
            &make_env_at_minute(27.0, 35.0, 20.0, minute),
        ));
    }

    for (idx, snap) in snapshots.iter().enumerate().take(5) {
        assert_eq!(
            snap.mode,
            OperatingMode::Cooling,
            "two-speed AC must stay cooling during pre-escalation step {idx}"
        );
        assert!(
            (snap.runtime_fraction - 1.0).abs() < 1e-9,
            "low stage is saturated at full runtime under the large load before dwell expiry; got {} at step {idx}",
            snap.runtime_fraction
        );
    }

    let low_stage_kw = snapshots[0].electric_w;
    let high_stage_kw = snapshots[5].electric_w;
    assert!(
        snapshots[..5]
            .iter()
            .all(|snap| (snap.electric_w - low_stage_kw).abs() < 1e-9),
        "electric draw must stay locked to the low stage before the 300 s dwell expires"
    );
    assert!(
        high_stage_kw > low_stage_kw * 1.5,
        "after 300 s of sustained high load the controller must escalate to high speed; low={low_stage_kw:.4} kW high={high_stage_kw:.4} kW"
    );
    assert!(
        snapshots[5].sensible_w.abs() > snapshots[0].sensible_w.abs() * 1.5,
        "high stage after dwell expiry must remove materially more heat"
    );
}

#[test]
fn two_speed_ac_solved_low_stage_dwell_permits_later_escalation() {
    let registry = EquipmentRegistry::new();
    let cfg = two_speed_ac_config();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    eq.init(&cfg, &make_env_at_minute(27.0, 35.0, 20.0, 0))
        .unwrap();

    for minute in 0..=5 {
        hvac_step_snapshot_with_signal(
            eq.as_mut(),
            &make_env_at_minute(27.0, 35.0, 20.0, minute),
            Some(ControlSignal::IdealCapacity {
                capacity_w: -1_500.0,
                degraded: false,
            }),
        );
        assert_eq!(
            eq.telemetry().get("speed_index"),
            Some(0.0),
            "the partial request must keep stage 0 selected at minute {minute}"
        );
    }

    hvac_step_snapshot(eq.as_mut(), &make_env_at_minute(27.0, 35.0, 20.0, 6));
    assert_eq!(
        eq.telemetry().get("speed_index"),
        Some(1.0),
        "six continuous minutes on stage 0 satisfy the 300 s dwell, so a starved full-duty call must escalate"
    );
}

#[test]
fn two_speed_ac_solver_stage_change_resets_dwell_for_starved_fallback() {
    let registry = EquipmentRegistry::new();
    let cfg = two_speed_ac_config();
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    eq.init(&cfg, &make_env_at_minute(27.0, 35.0, 20.0, 0))
        .unwrap();

    for minute in 0..=5 {
        hvac_step_snapshot_with_signal(
            eq.as_mut(),
            &make_env_at_minute(27.0, 35.0, 20.0, minute),
            Some(ControlSignal::IdealCapacity {
                capacity_w: -50_000.0,
                degraded: false,
            }),
        );
        assert_eq!(
            eq.telemetry().get("speed_index"),
            Some(1.0),
            "the solver's saturated request must select stage 1 at minute {minute}"
        );
    }

    hvac_step_snapshot_with_signal(
        eq.as_mut(),
        &make_env_at_minute(27.0, 35.0, 20.0, 6),
        Some(ControlSignal::IdealCapacity {
            capacity_w: -1_500.0,
            degraded: false,
        }),
    );
    assert_eq!(eq.telemetry().get("speed_index"), Some(0.0));
    assert_eq!(
        eq.telemetry().get("time_at_current_speed_s"),
        Some(60.0),
        "the solver-driven move to stage 0 must restart its dwell"
    );

    hvac_step_snapshot(eq.as_mut(), &make_env_at_minute(27.0, 35.0, 20.0, 7));
    assert_eq!(
        eq.telemetry().get("speed_index"),
        Some(0.0),
        "a starved full-duty call must not inherit the previous stage's completed dwell"
    );
}

// ---------------------------------------------------------------------------
// 19. Heat-pump heating lockout matrix switches among HP, ER, and Off
//
// With hp_lockout_temp_c = 10 C and er_lockout_temp_c = 5 C:
//   outdoor > 10 C  -> compressor heating is available, ER locked out
//   5 C < outdoor <= 10 C -> HP locked out and ER still blocked -> no heat
//   outdoor <= 5 C -> HP locked out and ER permitted
// ---------------------------------------------------------------------------
#[test]
fn ashp_lockout_matrix_matches_outdoor_thresholds() {
    let registry = EquipmentRegistry::new();
    let cfg = EquipmentConfig::from_typed(
        "ashp".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(8_000.0),
                heating_eir: Some(3.412_141_633 / 9.0),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                backup_fuel: None,
                backup_capacity_w: Some(5_000.0),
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
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(27.0),
                    ..Default::default()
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
            hp_lockout_temp_c: Some(10.0),
            er_lockout_temp_c: Some(5.0),
            max_oat_supplemental_c: Some(50.0),
            er_setpoint_offset_c: None,
            er_hard_lockout_time_s: None,
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            heating_capacity_retention_fraction: None,
            heating_capacity_retention_temp_c: None,
            defrost: DefrostConfig::default(),
            crankcase_capacity_curve_coeffs: None,
            crankcase_heater_threshold_c: None,
            crankcase_heater_w: None,
        },
    )
    .unwrap();

    let mut mild = registry.create("ASHP Heater", cfg.clone()).unwrap();
    mild.init(&cfg, &make_env_at_minute(17.0, 12.0, 11.0, 0))
        .unwrap();
    let mild_step = hvac_step_snapshot_with_signal(
        mild.as_mut(),
        &make_env_at_minute(17.0, 12.0, 11.0, 0),
        Some(ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        }),
    );
    assert_eq!(
        mild_step.mode,
        OperatingMode::HeatingHP,
        "outdoor air above the HP lockout should allow compressor-only heating"
    );
    assert!(mild_step.sensible_w > 0.0);

    let mut shoulder = registry.create("ASHP Heater", cfg.clone()).unwrap();
    shoulder
        .init(&cfg, &make_env_at_minute(17.0, 7.0, 11.0, 0))
        .unwrap();
    let shoulder_step = hvac_step_snapshot_with_signal(
        shoulder.as_mut(),
        &make_env_at_minute(17.0, 7.0, 11.0, 0),
        Some(ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        }),
    );
    assert_eq!(
        shoulder_step.mode,
        OperatingMode::Off,
        "between the ER and HP lockouts neither heat source should be available"
    );
    assert!(
        (shoulder_step.electric_w - 50.0).abs() < 1e-6,
        "only the 50 W crankcase standby heater draws between the lockouts; got {:.3} W",
        shoulder_step.electric_w
    );
    assert!(shoulder_step.sensible_w.abs() < 1e-6);

    let mut cold = registry.create("ASHP Heater", cfg.clone()).unwrap();
    cold.init(&cfg, &make_env_at_minute(17.0, 0.0, 11.0, 0))
        .unwrap();
    let cold_step = hvac_step_snapshot_with_signal(
        cold.as_mut(),
        &make_env_at_minute(17.0, 0.0, 11.0, 0),
        Some(ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        }),
    );
    assert_eq!(
        cold_step.mode,
        OperatingMode::HeatingER,
        "below the ER lockout the backup element should carry the heating call"
    );
    assert!(cold_step.sensible_w > 0.0);
}

// ---------------------------------------------------------------------------
// Defrost model consolidation: one model owns the penalty.
//
// The discrete frost cycle (DefrostCycleTracker) resolves the continuous
// EnergyPlus ERM 26.1 on-demand model into explicit events. Its documented
// contract (defrost.rs) is "the same average time-in-defrost as the
// continuous model": the FSM's Defrosting fraction must equal the continuous
// time fraction, and the continuous model's average multipliers must not be
// applied on top of the FSM's phases.
//
// The probe conditions mirror the composed-run probe: an ASHP held at a
// static operating point (constant environment, always calling, no fan, no
// backup) for 48 h at 60 s steps, 1 C and RH 85 percent (humidity ratio
// 0.003447), with a 10 h warm-up so the frost EWMA reaches steady state.
// ---------------------------------------------------------------------------

use hares_equipment::hvac::heat_pump::constants::DEFROST_CAPACITY_MULTIPLIER_BASE;

/// Static winter environment at 1 C / RH 85 percent for the defrost probe.
fn defrost_probe_env() -> EnvironmentState {
    let mut env = make_env(18.0, 1.0, 0.3);
    env.weather.outdoor_humidity_ratio = 0.003_447;
    env.weather.outdoor_wet_bulb_c = 0.3;
    env.time_res = chrono::Duration::seconds(10);
    env
}

/// Full ASHP configuration for the defrost probe (10 kW, EIR 0.35, no backup).
fn defrost_probe_config(defrost: DefrostConfig) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "defrost_probe".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(0.0),
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(8_000.0),
                cooling_eir: Some(0.35),
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: false,
                shr: Some(0.85),
                fan_power_w: Some(0.0),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(27.0),
                    ..Default::default()
                },
                er_stages: 1,
                ..Default::default()
            },
            defrost,
            ..Default::default()
        },
    )
    .expect("typed ASHP config for the defrost probe")
}

struct DefrostProbeRun {
    n_steps: usize,
    n_warmup: usize,
    n_defrosting: usize,
    n_accumulating: usize,
    /// Sum of the defrost capacity multiplier over Accumulating steps.
    capmult_sum: f64,
    /// Sum of the defrost extra power over Accumulating steps (W).
    accumulating_extra_w: f64,
    /// Sum of the defrost extra power over all measured steps (W).
    total_extra_w: f64,
    /// Sum of the delivered thermal output over all measured steps (W).
    total_thermal_w: f64,
    /// Sum of the defrost time fraction over Accumulating steps.
    tf_sum: f64,
    /// Sum of the defrost extra power over Defrosting steps (W).
    defrosting_extra_w: f64,
}

impl DefrostProbeRun {
    fn measured_steps(&self) -> usize {
        self.n_steps - self.n_warmup
    }
}

/// Run the defrost probe: 48 h at 10 s steps with a 100 min warm-up at a
/// static operating point, accumulating the defrost telemetry after the
/// warm-up. The 10 s timestep resolves the 210 s defrost event into 21 whole
/// steps and keeps the trigger's step-boundary overshoot under half a
/// percent of the duty; coarser steps quantize the event upward and wobble
/// the realized duty by O(period/window).
fn defrost_probe_run(defrost: DefrostConfig) -> DefrostProbeRun {
    defrost_probe_run_at_dt(defrost, 10, 17_280, 600)
}

/// The defrost probe at an arbitrary timestep: `n_steps` steps of `dt_secs`
/// seconds, the first `n_warmup` of them discarded as warm-up. The static
/// operating point and the telemetry accumulation are the 10 s probe's.
fn defrost_probe_run_at_dt(
    defrost: DefrostConfig,
    dt_secs: i64,
    n_steps: usize,
    n_warmup: usize,
) -> DefrostProbeRun {
    use hares_types::telemetry_keys as tk;

    let mut env = defrost_probe_env();
    env.time_res = chrono::Duration::seconds(dt_secs);
    let dt = Duration::from_secs(dt_secs as u64);

    let registry = EquipmentRegistry::new();
    let cfg = defrost_probe_config(defrost);
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();

    let mut run = DefrostProbeRun {
        n_steps,
        n_warmup,
        n_defrosting: 0,
        n_accumulating: 0,
        capmult_sum: 0.0,
        accumulating_extra_w: 0.0,
        total_extra_w: 0.0,
        total_thermal_w: 0.0,
        tf_sum: 0.0,
        defrosting_extra_w: 0.0,
    };
    for step_index in 0..n_steps {
        let mut ports = make_ports();
        eq.update_control(&env);
        eq.step(&env, dt, &mut ports).unwrap();
        if step_index < n_warmup {
            continue;
        }
        let tel = eq.telemetry();
        let state = tel.get(tk::DEFROST_CYCLE_STATE).unwrap_or(0.0);
        let extra = tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0);
        run.total_extra_w += extra;
        run.total_thermal_w += tel.get("thermal_output_w").unwrap_or(0.0);
        if state == 1.0 {
            run.n_defrosting += 1;
            run.defrosting_extra_w += extra;
        } else {
            run.n_accumulating += 1;
            run.capmult_sum += tel.get(tk::DEFROST_CAPACITY_MULTIPLIER).unwrap_or(1.0);
            run.accumulating_extra_w += extra;
            run.tf_sum += tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0);
        }
    }
    run
}

/// The FSM's Defrosting fraction must equal the continuous model's time
/// fraction (the documented duty). The old trigger divided the cycle duration
/// by the time fraction while frost accumulated at dt x tf per step, so the
/// FSM under-fired its own documented duty by about 1/tf (duty tf^2, not tf).
#[test]
fn defrost_fsm_duty_matches_documented_time_fraction() {
    let run = defrost_probe_run(DefrostConfig::default());
    assert!(
        run.n_defrosting > 0,
        "the discrete frost cycle must fire at 1 C / RH 85 percent for this probe to be meaningful"
    );
    let f_disc = run.n_defrosting as f64 / run.measured_steps() as f64;
    let tf_avg = run.tf_sum / run.n_accumulating as f64;
    assert!(
        (f_disc - tf_avg).abs() < 0.05 * tf_avg,
        "the FSM duty {f_disc:.5} must match the documented duty (the continuous \
         time fraction {tf_avg:.5}); a trigger that under-fires stacks a second \
         duty factor on the continuous model's own",
    );
}

/// On Accumulating steps no continuous-model multipliers may apply on top of
/// the frost cycle: the capacity multiplier is the bare frost derate (the
/// duty factor belongs to the FSM's events) and no average defrost power is
/// metered (the defrost draw belongs to the events).
#[test]
fn defrost_accumulating_steps_apply_the_frost_derate_once() {
    let run = defrost_probe_run(DefrostConfig::default());
    assert!(
        run.n_accumulating > 0,
        "the probe must see Accumulating steps for this pin to be meaningful"
    );
    let capmult_avg = run.capmult_sum / run.n_accumulating as f64;
    assert_eq!(
        run.accumulating_extra_w, 0.0,
        "Accumulating steps must meter no average defrost power; the defrost \
         draw belongs to the FSM's events, not stacked under them"
    );
    assert!(
        (capmult_avg - DEFROST_CAPACITY_MULTIPLIER_BASE).abs() < 1e-9,
        "Accumulating steps must carry the bare frost derate \
         {DEFROST_CAPACITY_MULTIPLIER_BASE} (the duty factor is the FSM's), \
         got {capmult_avg:.5}"
    );
}

/// The plan's accumulated-energy pin: with the discrete frost cycle enabled,
/// 48 h at 0-2 C / RH 85 percent delivers the same total heating energy as
/// the continuous model alone (within 1 percent), because the FSM resolves
/// the continuous model's average penalty into events of the same cycle
/// average instead of stacking a second duty factor under it.
#[test]
fn defrost_accumulated_energy_discrete_matches_continuous() {
    let continuous = defrost_probe_run(DefrostConfig {
        defrost_discrete_cycle: false,
        ..DefrostConfig::default()
    });
    let discrete = defrost_probe_run(DefrostConfig::default());

    assert!(
        continuous.n_defrosting == 0,
        "the continuous run's tracker must stay dormant"
    );
    assert!(
        discrete.n_defrosting > 0,
        "the discrete run's frost cycle must fire at 1 C / RH 85 percent"
    );

    let heat_ratio = discrete.total_thermal_w / continuous.total_thermal_w;
    assert!(
        (heat_ratio - 1.0).abs() < 0.01,
        "the discrete cycle's delivered heat must match the continuous model \
         alone within 1 percent, got a ratio of {heat_ratio:.4} \
         (discrete {:.1} W vs continuous {:.1} W over {} steps)",
        discrete.total_thermal_w,
        continuous.total_thermal_w,
        discrete.measured_steps()
    );
}

/// The discrete run's defrost-electric integral must equal the continuous
/// model's extra_power_w integral (within 1 percent): the event draw is the
/// continuous average concentrated into the event window.
#[test]
fn defrost_discrete_defrost_electric_matches_continuous_integral() {
    let continuous = defrost_probe_run(DefrostConfig {
        defrost_discrete_cycle: false,
        ..DefrostConfig::default()
    });
    let discrete = defrost_probe_run(DefrostConfig::default());

    assert!(
        continuous.total_extra_w > 0.0,
        "the continuous model must meter defrost power at these conditions"
    );
    let ratio = discrete.total_extra_w / continuous.total_extra_w;
    assert!(
        (ratio - 1.0).abs() < 0.01,
        "the discrete cycle's defrost-electric integral must match the continuous \
         model's extra_power_w integral within 1 percent, got a ratio of {ratio:.4} \
         (discrete {:.1} W vs continuous {:.1} W)",
        discrete.total_extra_w,
        continuous.total_extra_w
    );
}

// ---------------------------------------------------------------------------
// The coarse-dt guard
//
// The defrost consolidation's own measurement (the measurement ledger's
// coarse-dt duty table) exposed the coarse-timestep regression it carried:
// at steps coarse against the 210 s event the event occupies whole steps and
// the realized duty quantizes upward, 1.00x the documented time fraction at
// 10 s, 1.12x at 60 s, 1.33x at 300 s, 2.66x at 900 s and 5.32x at 3600 s
// (at 3600 s the ASHP delivered zero heat every other frost hour). The
// coarse-dt guard (the defrost entry in docs/PHYSICS_DECISIONS.md) selects
// the continuous model when the step exceeds the cycle duration, and these
// tests pin the duty bound and the boundary.
// ---------------------------------------------------------------------------

/// The duty bound's named tolerance: the realized duty's multiple of the
/// documented time fraction must sit within 1.0 plus or minus this at every
/// grid step. The discrete regime's own quantization at the 60 s grid point
/// (the 210 s event spans four whole 60 s steps, 240 s over 210 s: 1.14 at
/// worst) passes with margin; the coarse-step regime's readings (1.33 at
/// 300 s, 2.66 at 900 s, 5.32 at 3600 s) fail it. The defrost entry in
/// docs/PHYSICS_DECISIONS.md documents the bound.
const DUTY_BOUND_TOLERANCE: f64 = 0.25;

/// The suite's timestep grid (s): the defrost duty's convergence is asserted
/// at every one.
const DEFROST_GRID_S: [i64; 5] = [10, 60, 300, 900, 3600];

/// One grid probe pair at `dt_secs`: the discrete default and the continuous
/// model alone, over a 48 h measured window after a 6,000 s warm-up (the
/// EWMA's tau is 600 s, so even the 3,600 s step's two warm-up steps
/// converge it).
fn defrost_grid_probe_pair(dt_secs: i64) -> (DefrostProbeRun, DefrostProbeRun) {
    let n_warmup = ((6_000 + dt_secs - 1) / dt_secs) as usize;
    let n_measured = (172_800 / dt_secs) as usize;
    let n_steps = n_warmup + n_measured;
    let continuous = defrost_probe_run_at_dt(
        DefrostConfig {
            defrost_discrete_cycle: false,
            ..DefrostConfig::default()
        },
        dt_secs,
        n_steps,
        n_warmup,
    );
    let discrete = defrost_probe_run_at_dt(DefrostConfig::default(), dt_secs, n_steps, n_warmup);
    (continuous, discrete)
}

/// The defrost duty's over-application bound: the realized duty, as a
/// multiple of the documented time fraction, must sit within
/// [`DUTY_BOUND_TOLERANCE`] of 1.0 at every timestep in the suite's grid.
/// The multiple is read off the defrost-electric integral (the discrete run
/// over the continuous model's own at the same step): in the quantized
/// regime the event draw is the continuous average divided by the duty, so
/// the integral ratio equals the Defrosting-step fraction's multiple of the
/// documented fraction, and above the coarse-dt guard's boundary the
/// discrete run IS the continuous run. RED at the defrost consolidation's
/// parent with that record's coarse-dt readings (1.33 at 300 s, 2.66 at
/// 900 s, 5.32 at 3600 s).
#[test]
fn defrost_duty_stays_within_the_documented_fraction_at_every_grid_step() {
    let mut table = Vec::new();
    let mut violations = Vec::new();
    for &dt_secs in &DEFROST_GRID_S {
        let (continuous, discrete) = defrost_grid_probe_pair(dt_secs);
        assert!(
            continuous.total_extra_w > 0.0,
            "the continuous model must meter defrost power at {dt_secs} s steps \
             for the bound to be meaningful"
        );
        assert!(
            discrete.n_defrosting > 0 || dt_secs > 210,
            "the discrete cycle must fire at {dt_secs} s steps (inside the discrete \
             regime) for the bound to be meaningful"
        );
        let multiple = discrete.total_extra_w / continuous.total_extra_w;
        let duty_fraction = discrete.n_defrosting as f64 / discrete.measured_steps() as f64;
        table.push(format!(
            "dt {dt_secs:>4} s: the Defrosting-step fraction {duty_fraction:.5}, the \
             duty's multiple of the documented fraction {multiple:.4}"
        ));
        if (multiple - 1.0).abs() > DUTY_BOUND_TOLERANCE {
            violations.push(format!(
                "at {dt_secs} s steps the multiple is {multiple:.4} (the Defrosting-step \
                 fraction {duty_fraction:.5})"
            ));
        }
    }
    println!(
        "the defrost duty table (the realized duty's multiple of the documented time fraction):"
    );
    for line in &table {
        println!("{line}");
    }
    assert!(
        violations.is_empty(),
        "the defrost duty's over-application bound fails: {}. The bound is 1.0 plus or \
         minus {DUTY_BOUND_TOLERANCE} at every grid step; the full table: {}. Steps longer \
         than the 210 s event must select the continuous model, whose own duty is the \
         documented fraction.",
        violations.join("; "),
        table.join("; ")
    );
}

/// The coarse-dt guard's boundary at one step each side: the discrete cycle
/// still owns the multipliers at and below the 210 s event duration (at
/// exactly the boundary the event is one whole step and the documented duty
/// holds) and the continuous model owns them above it (its metering then
/// matches the continuous-alone run bit for bit). This boundary is the
/// guard's new behavior surface; the defrost entry in
/// docs/PHYSICS_DECISIONS.md names it and its quantization edges.
#[test]
fn defrost_discrete_cycle_resolves_at_its_own_duration_and_yields_above_it() {
    // At and one step below the boundary: the discrete cycle fires.
    for dt_secs in [209_i64, 210] {
        let n_warmup = ((6_000 + dt_secs - 1) / dt_secs) as usize;
        let n_steps = n_warmup + (172_800 / dt_secs) as usize;
        let run = defrost_probe_run_at_dt(DefrostConfig::default(), dt_secs, n_steps, n_warmup);
        assert!(
            run.n_defrosting > 0,
            "the discrete cycle must still fire at {dt_secs} s steps: at or below the \
             210 s event duration the discrete model owns the multipliers"
        );
    }

    // One step above the boundary: the tracker stays dormant and the
    // discrete run's metering is the continuous model's own, bit for bit.
    let (continuous, discrete) = defrost_grid_probe_pair(211);
    assert_eq!(
        discrete.n_defrosting, 0,
        "the tracker must stay dormant above the 210 s event duration: the coarse-dt \
         guard selects the continuous model there"
    );
    assert_eq!(
        discrete.total_extra_w, continuous.total_extra_w,
        "above the boundary the discrete run's defrost-electric metering must be \
         bit-identical to the continuous model's own"
    );
    assert_eq!(
        discrete.total_thermal_w, continuous.total_thermal_w,
        "above the boundary the discrete run's delivered heat must be bit-identical \
         to the continuous model's own"
    );
}
