//! Integration tests for water heater equipment models.
//!
//! These tests exercise the public API of each WH type through the `Equipment`
//! trait. They assert physics invariants rather than exact floating-point values;
//! tolerances reflect real tank-simulation uncertainty (0.1 °C for temperature,
//! 2% for energy balance given the trapezoidal approximation of per-step averages).

use std::time::Duration;

use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
use hares_equipment::water_heater::gas::GasWH;
use hares_equipment::water_heater::heat_pump_wh::HeatPumpWH;
use hares_equipment::water_heater::indirect_tank::IndirectTank;
use hares_equipment::water_heater::resistance::ResistanceWH;
use hares_equipment::water_heater::tankless::TanklessWH;
use hares_equipment::water_heater::{StratifiedTank, StratifiedTankConfig};
use hares_equipment::{
    DHW_DEMAND_LOOP, ElectricResistanceWaterHeaterConfig, Equipment, EquipmentConfig,
    EquipmentContinuityState, GasWaterHeaterConfig, HeatPumpWaterHeaterConfig, IndirectTankConfig,
    TanklessWaterHeaterConfig, WaterHeaterContinuityState,
};
use hares_physics::constants::CP_LIQUID_WATER_J_KG_K;
use hares_physics::water_density_kg_m3;
use hares_types::{
    BoundaryPolicy, ControlCapabilities, ControlSignal, DayFilter, DistributionKind, DomainUpdate,
    DutyCycleComponent, EnvironmentState, FuelType, GridState, OperatingMode, PortSlots,
    SCHEDULE_DOMAIN_ID, ScheduleSourceConfig, TimeWindow, UsageGroup, WeatherState, ZoneId,
    ZoneState, telemetry_keys as tk,
};

// ── Shared test helpers ──────────────────────────────────────────────────────

fn make_env(zone_temp_c: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: zone_temp_c,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: zone_temp_c,
            outdoor_humidity_ratio: 0.005,
            wind_speed_m_s: 1.5,
            wind_dir_deg: 0.0,
            ground_temp_c: zone_temp_c,
            mains_temp_c: 15.0,
            sky_temp_c: zone_temp_c - 5.0,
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
        equipment_core: Default::default(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: ChronoDuration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

/// Build a resistance WH config.
///
/// `max_tank_temp_c` is set to 300°C so the safety cutout never interferes
/// with the thermostat logic unless a test specifically overrides it.
fn resistance_config(
    setpoint_c: f64,
    deadband_c: f64,
    initial_tank_temp_c: f64,
    draw_flow_rate_kg_s: f64,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(setpoint_c),
            deadband_c: Some(deadband_c),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(initial_tank_temp_c),
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(draw_flow_rate_kg_s),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        },
    )
    .unwrap()
}

fn gas_config(
    setpoint_c: f64,
    deadband_c: f64,
    initial_tank_temp_c: f64,
    draw_flow_rate_kg_s: f64,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "GWH".to_string(),
        "Gas Water Heater".to_string(),
        GasWaterHeaterConfig {
            fan_power_w: None,
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            fuel_type: FuelType::Gas,
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(setpoint_c),
            deadband_c: Some(deadband_c),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(initial_tank_temp_c),
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(draw_flow_rate_kg_s),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            pilot_power_w: Some(0.0),
            flue_loss_fraction: None,
            skin_loss_fraction: None,
            ignition_type: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            // Required at init (no default may stand in for it); the value
            // is the burner fallback the config used to imply.
            conversion_efficiency: Some(0.78),
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            pilot_fraction_to_tank: None,
        },
    )
    .unwrap()
}

fn tankless_config(
    fuel_type: FuelType,
    setpoint_c: f64,
    inlet_temp_c: f64,
    draw_flow_rate_kg_s: f64,
    draw_flow_rate_source: Option<ScheduleSourceConfig>,
    mains_temp_c_source: Option<ScheduleSourceConfig>,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "TWH".to_string(),
        "Tankless Water Heater".to_string(),
        TanklessWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            fuel_type,
            energy_factor: Some(1.0),
            uniform_energy_factor: None,
            heating_capacity_w: Some(20_000.0),
            setpoint_c: Some(setpoint_c),
            parasitic_power_w: Some(0.0),
            performance_adjustment: Some(1.0),
            inlet_temp_c: Some(inlet_temp_c),
            draw_flow_rate_kg_s: Some(draw_flow_rate_kg_s),
            draw_flow_rate_source,
            mains_temp_c_source,
            appliance_draw_flow_rate_source: None,
            avg_water_draw_l_per_day: None,
            zone_type: None,
            min_flow_kg_s: None,
            min_flow_gpm: None,
            fixture_delivery_temp_c: None,
        },
    )
    .unwrap()
}

/// Step the WH, resetting port accumulators each call so readings are per-step.
fn step_wh(wh: &mut dyn Equipment, env: &EnvironmentState, ports: &mut PortSlots) {
    ports.electrical = Default::default();
    ports.fuel = Default::default();
    ports.thermal.iter_mut().for_each(|t| t.zero());
    ports.fluid.iter_mut().for_each(|f| f.zero());
    wh.step(env, Duration::from_secs(60), ports).unwrap();
}

// ── Test 1: resistance_wh_heats_to_setpoint ──────────────────────────────────

/// A loop-side water heater whose typed config carries no loop id fails
/// init naming the equipment: the loop id is stated input (its wiring's or
/// the loop allocator's assignment), loop 0 is the unassigned sentinel and
/// not a loop, and no stand-in loop is stepped on. The pre-fix code
/// accepted the absent id silently (`unwrap_or_default()`).
#[test]
fn init_without_a_loop_id_fails_naming_the_equipment() {
    let env = make_env(21.0);

    let gas_cfg = EquipmentConfig::from_typed(
        "GWH".to_string(),
        "Gas Water Heater".to_string(),
        GasWaterHeaterConfig {
            loop_id: None,
            ..gas_config(52.0, 2.0, 45.0, 0.0)
                .typed::<GasWaterHeaterConfig>()
                .expect("the test gas config reads as its type")
        },
    )
    .expect("the loop-less gas config builds");
    let mut gas = GasWH::new(gas_cfg.clone());
    let err = gas
        .init(&gas_cfg, &env)
        .expect_err("a gas WH with no loop id must fail init");
    let shown = err.to_string();
    assert!(
        shown.contains("Gas Water Heater") && shown.contains("no fluid loop id"),
        "the error names the equipment and the missing loop id: {shown}"
    );

    let resistance_cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            loop_id: None,
            ..resistance_config(52.0, 2.0, 40.0, 0.0)
                .typed::<ElectricResistanceWaterHeaterConfig>()
                .expect("the test resistance config reads as its type")
        },
    )
    .expect("the loop-less resistance config builds");
    let mut resistance = ResistanceWH::new(resistance_cfg.clone());
    let err = resistance
        .init(&resistance_cfg, &env)
        .expect_err("a resistance WH with no loop id must fail init");
    let shown = err.to_string();
    assert!(
        shown.contains("Electric Resistance Water Heater") && shown.contains("no fluid loop id"),
        "the error names the equipment and the missing loop id: {shown}"
    );

    // The heat pump water heater and the indirect tank take the same rule
    // (their inits call the shared require_loop_id); their in-src tests pin
    // their own classes.
}

/// A mains-temperature source whose read fails at init fails construction
/// naming the heater: corrupt schedule data is not the absence of a source.
/// The pre-fix code swallowed the read's error (`value_at().ok()`) and
/// silently substituted the weather's mains temperature.
#[test]
fn init_mains_source_read_failure_fails_naming_the_equipment() {
    let env = make_env(21.0);
    // No stated inlet temperature and a column source instead: the env
    // carries no schedule payload, so the source's read cannot resolve.
    let cfg = tankless_config(
        FuelType::Gas,
        50.0,
        0.0,
        0.0,
        None,
        Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 0,
            boundary: BoundaryPolicy::default(),
        }),
    )
    .typed::<TanklessWaterHeaterConfig>()
    .map(|typed| {
        EquipmentConfig::from_typed(
            "TWH".to_string(),
            "Tankless Water Heater".to_string(),
            TanklessWaterHeaterConfig {
                inlet_temp_c: None,
                ..typed
            },
        )
        .expect("the source-driven config builds")
    })
    .expect("the test config reads as its type");
    let mut twh = TanklessWH::new(cfg.clone());
    let err = twh
        .init(&cfg, &env)
        .expect_err("a source read failure at init must fail construction");
    let shown = err.to_string();
    assert!(
        shown.contains("Tankless Water Heater"),
        "the error names the equipment: {shown}"
    );
    assert!(
        shown.contains("schedule"),
        "the error carries the source's cause: {shown}"
    );
}

/// A cold tank heats measurably toward setpoint over multiple 1-minute steps.
///
/// Physics: default 4.5 kW element into a 50-gal (~189 kg) tank. Starting at
/// 40°C and targeting 52°C, the element runs continuously. After 60 steps
/// (1 hour) the tank must be well above the 40°C start and must not have
/// overshot the 52°C setpoint by more than one deadband width.
#[test]
fn resistance_wh_heats_to_setpoint() {
    let env = make_env(21.0);
    let cfg = resistance_config(52.0, 2.0, 40.0, 0.0);

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    for _ in 0..60 {
        step_wh(&mut wh, &env, &mut ports);
    }

    let temp = wh.telemetry().get("tank_avg_temp_c").unwrap();
    assert!(
        temp > 40.0 + 1.0,
        "tank must heat from 40°C toward 52°C setpoint; got {temp:.3}°C after 60 steps"
    );
    assert!(
        temp <= 52.0 + 0.5,
        "tank must not overshoot setpoint (52°C) significantly; got {temp:.3}°C"
    );

    // Verify the element has actually turned off once setpoint is reached.
    let final_power = wh.telemetry().get("electric_power_w").unwrap_or(0.0);
    if temp >= 52.0 {
        assert_eq!(
            final_power, 0.0,
            "element must be off after reaching setpoint; got {final_power:.2} W at {temp:.3}°C"
        );
    }
}

// ── Test 2: resistance_wh_off_at_setpoint ────────────────────────────────────

/// A tank already at setpoint draws zero power on the first step.
///
/// The hysteresis logic only calls for heat when the sensor node is at or below
/// `setpoint - deadband`. At exactly setpoint the off→on threshold is not met.
#[test]
fn resistance_wh_off_at_setpoint() {
    let env = make_env(21.0);
    let cfg = resistance_config(52.0, 2.0, 52.0, 0.0);

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    step_wh(&mut wh, &env, &mut ports);

    let power_w = wh.telemetry().get("electric_power_w").unwrap_or(0.0);
    assert_eq!(
        power_w, 0.0,
        "element power must be zero when tank starts at setpoint (52°C); got {power_w:.3} W"
    );
}

// ── Test 3: tank_cools_without_draw_or_heating ────────────────────────────────

/// A hot tank with element disabled loses heat to ambient via UA loss.
///
/// We set the setpoint below the initial temperature so the thermostat never
/// calls for heat, and verify the tank temperature drops over time.
#[test]
fn tank_cools_without_draw_or_heating() {
    let env = make_env(21.0);
    // Setpoint well below initial → element never fires; tank cools passively.
    let cfg = resistance_config(40.0, 2.0, 52.0, 0.0);

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    // Run for 2 hours to accumulate meaningful UA loss (UA ≈ 2 W/K, ΔT ≈ 31 K → ~62 W).
    for _ in 0..120 {
        step_wh(&mut wh, &env, &mut ports);
    }

    let temp = wh.telemetry().get("tank_avg_temp_c").unwrap();
    assert!(
        temp < 52.0 - 0.1,
        "tank must cool at least 0.1°C from 52°C due to UA losses; got {temp:.4}°C"
    );
}

// ── Test 4: draw_cools_tank_proportionally ────────────────────────────────────

/// A larger draw rate produces a larger temperature drop than a smaller draw.
///
/// Element is disabled by keeping setpoint below initial. Cold mains water
/// (default 15°C) displaces hot water in proportion to flow rate.
#[test]
fn draw_cools_tank_proportionally() {
    let env = make_env(21.0);
    // Setpoint well below initial → element stays off; cold mains replaces hot water.

    let measure = |draw_kg_s: f64| -> f64 {
        let cfg = resistance_config(40.0, 2.0, 52.0, draw_kg_s);
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env).unwrap();
        let mut ports = PortSlots::from_declarations(wh.ports());
        // 10 steps at 0.10 kg/s = 60 L of draw total -- well within a 50-gal tank.
        for _ in 0..10 {
            step_wh(&mut wh, &env, &mut ports);
        }
        wh.telemetry().get("tank_avg_temp_c").unwrap()
    };

    let temp_small = measure(0.01);
    let temp_large = measure(0.10);

    assert!(
        temp_large < temp_small,
        "larger draw (0.10 kg/s → {temp_large:.4}°C) must cool tank more than \
         smaller draw (0.01 kg/s → {temp_small:.4}°C)"
    );
    // Both draws must produce a detectable cooling from the 52°C start.
    assert!(
        temp_small < 52.0,
        "small draw must cool below 52°C; got {temp_small:.4}°C"
    );
    assert!(
        temp_large < 52.0,
        "large draw must cool below 52°C; got {temp_large:.4}°C"
    );
}

// ── Test 5: gas_wh_consumes_gas_not_electricity ───────────────────────────────

/// A gas WH draws fuel (gas) when heating, not electricity.
///
/// With pilot_power_w=0 and no fan configured, a cold tank (40°C, setpoint 52°C)
/// must produce positive gas consumption and zero electric draw.
#[test]
fn gas_wh_consumes_gas_not_electricity() {
    let env = make_env(21.0);
    let cfg = gas_config(52.0, 2.0, 40.0, 0.0);

    let mut wh = GasWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    step_wh(&mut wh, &env, &mut ports);

    let gas_w = ports.fuel.get(FuelType::Gas);
    let electric_w = ports.electrical.load_power_w;

    assert!(
        gas_w > 0.0,
        "gas WH must report positive gas consumption when heating; got {gas_w:.2} W"
    );
    assert_eq!(
        electric_w, 0.0,
        "gas WH with no fan must draw zero electricity; got {electric_w:.6} W"
    );

    // Telemetry must be consistent with the port report.
    let telemetry_gas = wh.telemetry().get("fuel_input_w").unwrap_or(0.0);
    assert!(
        (telemetry_gas - gas_w).abs() < 1e-6,
        "telemetry fuel_input_w ({telemetry_gas:.2}) must match port value ({gas_w:.2})"
    );
}

#[test]
fn resistance_wh_uses_schedule_draw_source() {
    let mut env = make_env(21.0);
    env.domains.schedule.set_from(&DomainUpdate {
        domain_id: SCHEDULE_DOMAIN_ID,
        zone_temperatures_c: vec![],
        custom_payload: Some(vec![99.0, 0.05]),
        interzone_exchanges: Vec::new(),
    });

    let mut typed: ElectricResistanceWaterHeaterConfig = resistance_config(52.0, 2.0, 40.0, 0.0)
        .typed()
        .expect("typed resistance config");
    typed.draw_flow_rate_source = Some(ScheduleSourceConfig::ColumnRef {
        col_idx: 1,
        boundary: BoundaryPolicy::Clamp,
    });
    let cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        typed,
    )
    .unwrap();

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    step_wh(&mut wh, &env, &mut ports);

    let draw_kg_s = wh.telemetry().get("draw_flow_rate_kg_s").unwrap_or(-1.0);
    assert!(
        (draw_kg_s - 0.05).abs() < 1e-12,
        "resistance WH draw schedule must override config draw; got {draw_kg_s:.6} kg/s"
    );
}

#[test]
fn gas_wh_uses_schedule_draw_source() {
    let mut env = make_env(21.0);
    env.domains.schedule.set_from(&DomainUpdate {
        domain_id: SCHEDULE_DOMAIN_ID,
        zone_temperatures_c: vec![],
        custom_payload: Some(vec![99.0, 0.05]),
        interzone_exchanges: Vec::new(),
    });

    let mut typed: GasWaterHeaterConfig = gas_config(52.0, 2.0, 40.0, 0.0)
        .typed()
        .expect("typed gas config");
    typed.draw_flow_rate_source = Some(ScheduleSourceConfig::ColumnRef {
        col_idx: 1,
        boundary: BoundaryPolicy::Clamp,
    });
    let cfg = EquipmentConfig::from_typed("GWH".to_string(), "Gas Water Heater".to_string(), typed)
        .unwrap();

    let mut wh = GasWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    step_wh(&mut wh, &env, &mut ports);

    let draw_kg_s = wh.telemetry().get("draw_flow_rate_kg_s").unwrap_or(-1.0);
    assert!(
        (draw_kg_s - 0.05).abs() < 1e-12,
        "gas WH draw schedule must override config draw; got {draw_kg_s:.6} kg/s"
    );
}

// ── Test 6: tankless_wh_uses_schedule_draw_and_mains_inputs ──────────────────

#[test]
fn tankless_wh_uses_schedule_draw_and_mains_inputs() {
    let mut env = make_env(21.0);
    env.weather.mains_temp_c = f64::NAN;
    env.domains.schedule.set_from(&DomainUpdate {
        domain_id: SCHEDULE_DOMAIN_ID,
        zone_temperatures_c: vec![],
        custom_payload: Some(vec![10.0, 0.05]),
        interzone_exchanges: Vec::new(),
    });

    let cfg = tankless_config(
        FuelType::Electric,
        60.0,
        25.0,
        0.10,
        Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 1,
            boundary: BoundaryPolicy::Clamp,
        }),
        Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 0,
            boundary: BoundaryPolicy::Clamp,
        }),
    );

    let mut wh = TanklessWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    step_wh(&mut wh, &env, &mut ports);

    let draw_kg_s = wh.telemetry().get("draw_flow_rate_kg_s").unwrap_or(-1.0);
    let thermal_w = wh.telemetry().get("thermal_output_w").unwrap_or(-1.0);
    let outlet_c = wh.telemetry().get("outlet_temp_c").unwrap_or(-1.0);

    assert!(
        (draw_kg_s - 0.05).abs() < 1e-12,
        "schedule draw must override config draw; got {draw_kg_s:.6} kg/s"
    );
    assert!(
        (thermal_w - (0.05 * hares_physics::constants::CP_LIQUID_WATER_J_KG_K * (40.6 - 10.0)))
            .abs()
            < 1e-6,
        "tankless thermal output must use the tempered fixture load (schedule draw and mains temp); got {thermal_w:.3} W"
    );
    assert!(
        (outlet_c - 60.0).abs() < 1e-12,
        "tankless outlet should reach the setpoint when demand is within capacity; got {outlet_c:.6}°C"
    );
}

// Construction is infallible (placeholder metadata for a malformed payload);
// the fail-closed rejection with full context happens at init.
#[test]
fn tankless_wh_init_requires_typed_config() {
    let env = make_env(21.0);
    let cfg = EquipmentConfig::with_payload(
        "TWH".to_string(),
        "Tankless Water Heater".to_string(),
        Default::default(),
    );
    let mut wh = TanklessWH::new(cfg.clone());
    let err = wh
        .init(&cfg, &env)
        .expect_err("a raw-payload tankless config must be rejected at init");
    let shown = err.to_string();
    assert!(
        shown.contains("Tankless Water Heater requires typed config"),
        "the error names the equipment and the typed-config requirement: {shown}"
    );
}

// ── Test 7: energy_conservation_over_draw_cycle ───────────────────────────────

/// Energy balance over a draw cycle for a 1-node resistance WH with near-zero UA.
///
/// With UA=1e-6 W/K (≈ zero standby loss), the only significant energy flows
/// are electrical input and draw loss:
///   ΔE_tank = E_in_electrical − E_draw_loss
///
/// Draw loss per step is approximated as:
///   E_draw = m_dot × Cp × (tank_temp − mains_temp) × dt
///
/// The balance is checked within 2% of total electrical input, which accounts
/// for the trapezoidal integration error of using per-step average temperatures.
#[test]
fn energy_conservation_over_draw_cycle() {
    let env = make_env(21.0);

    let cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            // 1e-6 W/K ≈ zero standby loss for conservation test
            ua_w_per_k: Some(1e-6),
            setpoint_c: Some(80.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(20.0),
            tank_nodes: Some(1),
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.02),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        },
    )
    .unwrap();

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    // 50-gal tank: 50 US gal × 3.78541 L/gal = 189.27 L ≈ 189.27 kg of water.
    let water_mass_kg = 189.27_f64;
    let cp_j_per_kg_k = 4183.0_f64;
    let thermal_mass = water_mass_kg * cp_j_per_kg_k;

    let dt_s = 60.0_f64;
    let n_steps = 30_u32;
    let mains_temp_c = 15.0_f64;
    let draw_kg_s = 0.02_f64;

    let initial_temp_c = 20.0_f64;
    let mut total_electric_j = 0.0_f64;
    let mut total_draw_heat_j = 0.0_f64;

    for _ in 0..n_steps {
        ports.electrical = Default::default();
        ports.fluid.iter_mut().for_each(|f| f.zero());

        wh.step(&env, Duration::from_secs(dt_s as u64), &mut ports)
            .unwrap();

        let electric_w = wh.telemetry().get("electric_power_w").unwrap_or(0.0);
        total_electric_j += electric_w * dt_s;

        // Heat removed by draw: m_dot × Cp × (tank_temp − mains_temp) per step.
        let tank_temp = wh.telemetry().get("tank_avg_temp_c").unwrap_or(0.0);
        let draw_heat_w = draw_kg_s * cp_j_per_kg_k * (tank_temp - mains_temp_c).max(0.0);
        total_draw_heat_j += draw_heat_w * dt_s;
    }

    let final_temp_c = wh.telemetry().get("tank_avg_temp_c").unwrap_or(0.0);
    let delta_tank_energy_j = thermal_mass * (final_temp_c - initial_temp_c);

    // Balance: ΔE_tank ≈ E_in_electrical − E_draw_loss  (UA=0 → no standby loss)
    let expected_delta_j = total_electric_j - total_draw_heat_j;

    // 2% tolerance: draw heat estimate uses end-of-step temperature (trapezoidal error).
    let tolerance = 0.02 * total_electric_j.abs().max(1.0);
    assert!(
        (delta_tank_energy_j - expected_delta_j).abs() < tolerance,
        "energy balance violation: ΔE_tank={delta_tank_energy_j:.1} J, \
         expected≈{expected_delta_j:.1} J (E_elec={total_electric_j:.1}, \
         E_draw={total_draw_heat_j:.1}); tolerance={tolerance:.1} J"
    );
}

// ── Test 8: setpoint_control_changes_target ───────────────────────────────────

/// A ThermalSetpoint control signal updates the active setpoint.
///
/// Start with a low setpoint (45°C), run until the tank satisfies it, then
/// raise the setpoint to 55°C and verify the element re-engages.
#[test]
fn setpoint_control_changes_target() {
    let env = make_env(21.0);
    // 40°C start, setpoint 45°C, deadband 2°C → floor = 43°C; 40 < 43 so element fires.
    let cfg = resistance_config(45.0, 2.0, 40.0, 0.0);

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    // Run until setpoint is satisfied (at most 60 steps).
    for _ in 0..60 {
        step_wh(&mut wh, &env, &mut ports);
        let temp = wh.telemetry().get("tank_avg_temp_c").unwrap_or(0.0);
        if temp >= 45.0 {
            break;
        }
    }

    // Step until element turns off. With a multi-node tank, the average may reach
    // setpoint before the upper-node thermostat sensor does, so allow a few steps
    // for stratification equilibration. In a correct implementation this takes at
    // most 2-3 steps after the average hits setpoint.
    let mut element_off = false;
    for _ in 0..10 {
        step_wh(&mut wh, &env, &mut ports);
        let power = wh.telemetry().get("electric_power_w").unwrap_or(1.0);
        if power < 1.0 {
            element_off = true;
            break;
        }
    }
    assert!(
        element_off,
        "element must turn off within 10 steps of tank average reaching setpoint"
    );

    // Raise setpoint to 55°C; tank is ~45°C which is below the new deadband floor (53°C).
    wh.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(55.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();

    step_wh(&mut wh, &env, &mut ports);

    let power_after = wh.telemetry().get("electric_power_w").unwrap_or(0.0);
    assert!(
        power_after > 0.0,
        "element must re-engage after setpoint raised to 55°C (tank ~45°C < 53°C floor); \
         got {power_after:.2} W"
    );
}

// ── Test 9: max_tank_temp_safety_limit ────────────────────────────────────────

/// The safety cutout prevents any tank node from exceeding max_tank_temp_c.
///
/// We use a valid config for init (setpoint < max_tank_temp - deadband) and
/// then lower the runtime max_tank_temp_c so the thermostat keeps calling for
/// heat while the safety mechanism cuts out before the temperature exceeds the
/// lowered limit.
#[test]
fn max_tank_temp_safety_limit() {
    let env = make_env(21.0);
    let max_temp_c = 55.0_f64;

    let cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(80.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(90.0),
            initial_tank_temp_c: Some(40.0),
            tank_nodes: Some(1),
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        },
    )
    .unwrap();

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();

    // Lower the runtime safety limit below the setpoint so the thermostat
    // keeps calling for heat while the safety cutout enforces the cap.
    wh.set_max_tank_temp_c(max_temp_c);

    let mut ports = PortSlots::from_declarations(wh.ports());

    for step in 0..60 {
        step_wh(&mut wh, &env, &mut ports);

        let tank_temp = wh.telemetry().get("tank_avg_temp_c").unwrap_or(0.0);
        // The safety cutout fires at the START of each step (before heat injection).
        // But the PREVIOUS step may have injected heat that pushed the tank above
        // max_temp_c. One timestep of overshoot is physically unavoidable:
        //   ΔT = P × dt / (m × Cp) = 4500 × 60 / (189.27 × 4183) ≈ 0.341°C
        // Allow exactly one timestep margin.
        let one_step_overshoot_c = 0.35;
        assert!(
            tank_temp <= max_temp_c + one_step_overshoot_c,
            "tank temperature ({tank_temp:.4}°C) must not exceed max_tank_temp_c \
             ({max_temp_c}°C) + {one_step_overshoot_c}°C (one timestep overshoot) \
             at step {step}"
        );
    }

    // After cutout engages, element must be off.
    let final_power = wh.telemetry().get("electric_power_w").unwrap_or(0.0);
    let final_temp = wh.telemetry().get("tank_avg_temp_c").unwrap_or(0.0);

    assert!(
        final_temp >= max_temp_c - 1.0,
        "tank must have approached max_temp_c before cutout; got {final_temp:.4}°C"
    );
    assert_eq!(
        final_power, 0.0,
        "element must be off when safety cutout is active; got {final_power:.2} W"
    );
}

// ── Additional physics invariant tests ───────────────────────────────────────

/// operating_mode telemetry must be consistent with measured electric power.
///
/// mode=1 (Heating) implies power > 0; mode=0 (Off) implies power == 0.
#[test]
fn operating_mode_consistent_with_power() {
    let env = make_env(21.0);
    let cfg = resistance_config(52.0, 2.0, 40.0, 0.0);

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    for _ in 0..120 {
        step_wh(&mut wh, &env, &mut ports);

        let mode = wh.telemetry().get("operating_mode").unwrap_or(0.0);
        let power = wh.telemetry().get("electric_power_w").unwrap_or(0.0);

        if mode > 0.5 {
            assert!(
                power > 0.0,
                "operating_mode=Heating must imply positive electric_power_w; got {power:.2} W"
            );
        } else {
            assert_eq!(
                power, 0.0,
                "operating_mode=Off must imply zero electric_power_w; got {power:.2} W"
            );
        }
    }
}

/// Gas WH: operating_mode=Heating implies positive fuel_input_w.
#[test]
fn gas_wh_mode_consistent_with_fuel_consumption() {
    let env = make_env(21.0);
    let cfg = gas_config(52.0, 2.0, 40.0, 0.0);

    let mut wh = GasWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    for _ in 0..120 {
        step_wh(&mut wh, &env, &mut ports);

        let mode = wh.telemetry().get("operating_mode").unwrap_or(0.0);
        let burner_w = wh.telemetry().get("burner_power_w").unwrap_or(0.0);
        let gas_w = wh.telemetry().get("fuel_input_w").unwrap_or(0.0);

        if mode > 0.5 {
            assert!(
                burner_w > 0.0,
                "operating_mode=Heating must imply positive burner_power_w; got {burner_w:.2}"
            );
            assert!(
                gas_w > 0.0,
                "operating_mode=Heating must imply positive fuel_input_w; got {gas_w:.2}"
            );
        } else {
            assert_eq!(
                burner_w, 0.0,
                "operating_mode=Off must imply zero burner_power_w; got {burner_w:.2}"
            );
        }
    }
}

/// tank_avg_temp_c must always be finite and within a physically plausible range.
#[test]
fn tank_avg_temp_always_physically_bounded() {
    let env = make_env(21.0);
    let cfg = resistance_config(52.0, 2.0, 40.0, 0.05);

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    for step in 0..60 {
        step_wh(&mut wh, &env, &mut ports);

        let temp = wh.telemetry().get("tank_avg_temp_c").unwrap_or(f64::NAN);
        assert!(
            temp.is_finite(),
            "tank_avg_temp_c must be finite at step {step}; got {temp}"
        );
        assert!(
            (0.0..=300.0).contains(&temp),
            "tank_avg_temp_c ({temp:.4}°C) out of physical range [0, 300] at step {step}"
        );
    }
}

/// ModeOverride::Off suppresses the element even when the tank is very cold.
#[test]
fn mode_override_off_suppresses_element() {
    let env = make_env(21.0);
    let cfg = resistance_config(52.0, 2.0, 10.0, 0.0);

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    wh.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();

    let mut ports = PortSlots::from_declarations(wh.ports());
    step_wh(&mut wh, &env, &mut ports);

    let power = wh.telemetry().get("electric_power_w").unwrap_or(0.0);
    assert_eq!(
        power, 0.0,
        "ModeOverride::Off must produce zero electric power even with cold tank; got {power:.2} W"
    );
}

/// Gas WH draw_flow_rate_kg_s telemetry must match the configured draw rate
/// when no appliance demand is present on the fluid port.
#[test]
fn gas_wh_draw_rate_telemetry_matches_config() {
    let env = make_env(21.0);
    let draw_rate = 0.03_f64;
    let cfg = gas_config(52.0, 2.0, 52.0, draw_rate);

    let mut wh = GasWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());

    step_wh(&mut wh, &env, &mut ports);

    let reported = wh.telemetry().get("draw_flow_rate_kg_s").unwrap_or(-1.0);
    assert!(
        (reported - draw_rate).abs() < 1e-6,
        "gas WH draw_flow_rate_kg_s telemetry must match config ({draw_rate}); got {reported:.6}"
    );
}

// ── Setpoint ramp rate tests ─────────────────────────────────────────────────

fn resistance_config_with_ramp(
    setpoint_c: f64,
    deadband_c: f64,
    initial_temp_c: f64,
    ramp_rate_c_per_min: f64,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(setpoint_c),
            deadband_c: Some(deadband_c),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(initial_temp_c),
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.0),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: Some(ramp_rate_c_per_min),
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        },
    )
    .unwrap()
}

fn resolved_setpoint_c(wh: &ResistanceWH) -> f64 {
    wh.resolved_parameters()
        .iter()
        .find(|p| p.name == "setpoint_c")
        .map(|p| p.value)
        .expect("setpoint_c is a resolved parameter")
}

/// A setpoint ramp advances by exactly one dt-scaled step per `step`, even
/// though the thermal pipeline runs `update_control` twice before each step.
/// `update_control` previews the ramped setpoint without committing it, so
/// repeated calls leave the resolved setpoint untouched.
#[test]
fn setpoint_ramp_rate_limits_change_speed() {
    let env = make_env(20.0);
    // ramp_rate = 6 C/min -> 0.1 C/s. dt = 60 s -> 6 C per step.
    let cfg = resistance_config_with_ramp(50.0, 5.0, 50.0, 6.0);
    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();

    wh.apply_control_unchecked(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(70.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();

    let mut ports = PortSlots::from_declarations(wh.ports());
    // The pipeline's Step 1c and Step 2a both preview before the step runs;
    // neither call may commit the ramp.
    wh.update_control(&env);
    wh.update_control(&env);
    assert_eq!(
        resolved_setpoint_c(&wh),
        50.0,
        "update_control must preview without committing the ramp"
    );

    for expected in [56.0, 62.0, 68.0, 70.0] {
        wh.update_control(&env);
        wh.update_control(&env);
        wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        ports.zero();
        assert_eq!(
            resolved_setpoint_c(&wh),
            expected,
            "each step must advance the ramp by exactly one 6 C step"
        );
    }

    // Command back to 50: one step ramps down by exactly 6 C, not 18 C.
    wh.apply_control_unchecked(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(50.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();
    wh.update_control(&env);
    wh.update_control(&env);
    wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(
        resolved_setpoint_c(&wh),
        64.0,
        "the downward ramp must advance exactly once per step"
    );
}

#[test]
fn no_ramp_rate_assigns_immediately() {
    let env = make_env(20.0);
    let cfg = resistance_config(50.0, 5.0, 50.0, 0.0);
    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();

    wh.apply_control_unchecked(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(70.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();

    let mut ports = PortSlots::from_declarations(wh.ports());
    wh.update_control(&env);
    wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // Without ramp rate, setpoint should immediately be 70.
    // With initial tank temp 50 and setpoint 70, deadband 5 → element fires at 65.
    // Tank is at 50, well below 65, so element should be on.
    let upper_power = wh.telemetry().get("upper_element_power_w").unwrap_or(0.0);
    assert!(
        upper_power > 0.0,
        "element should be on with immediate setpoint jump to 70"
    );
}

#[test]
fn ramp_rate_works_downward() {
    let env = make_env(20.0);
    // Start at 70, ramp down to 50 at 6 C/min
    let cfg = resistance_config_with_ramp(70.0, 5.0, 70.0, 6.0);
    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();

    wh.apply_control_unchecked(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(50.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();

    // Step 1: setpoint = 70 - 6 = 64
    let mut ports = PortSlots::from_declarations(wh.ports());
    wh.update_control(&env);
    wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // Tank is at ~70, setpoint moved to 64 → tank is above setpoint → element off
    let upper_power = wh.telemetry().get("upper_element_power_w").unwrap_or(-1.0);
    assert_eq!(
        upper_power, 0.0,
        "element should be off when tank ({}) is above ramped setpoint (64)",
        70.0
    );
}

#[test]
fn ramp_rate_checkpoint_round_trip() {
    let env = make_env(20.0);
    // ramp_rate = 6 C/min. Start at 50, target 70.
    let cfg = resistance_config_with_ramp(50.0, 5.0, 50.0, 6.0);
    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    assert_eq!(ResistanceWH::checkpoint_version(), 4);

    wh.apply_control_unchecked(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(70.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();

    // One step commits the 50 -> 56 ramp.
    let mut ports = PortSlots::from_declarations(wh.ports());
    wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(resolved_setpoint_c(&wh), 56.0);

    let state = wh.save_state().unwrap();
    let mut restored = ResistanceWH::new(cfg.clone());
    restored.init(&cfg, &env).unwrap();
    restored.load_state(&state).unwrap();
    assert_eq!(
        resolved_setpoint_c(&restored),
        56.0,
        "the committed ramped setpoint must survive the checkpoint"
    );

    // Without reissuing the command, the restored target must continue the
    // ramp from 56 -> 62, not reset to the configured 50 -> 56.
    ports.zero();
    restored
        .step(&env, Duration::from_secs(60), &mut ports)
        .unwrap();
    assert_eq!(
        resolved_setpoint_c(&restored),
        62.0,
        "the restored ramp must continue from the checkpointed setpoint"
    );
}

#[test]
fn dr_setpoint_offset_bypasses_ramp() {
    let env = make_env(20.0);
    // ramp_rate = 1 C/min → very slow ramp. Start tank at setpoint.
    let cfg = resistance_config_with_ramp(50.0, 5.0, 50.0, 1.0);
    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();

    // Apply a DR event: Critical level drops setpoint by -10 C immediately
    wh.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: hares_types::DRLevel::Critical,
        duration_s: Some(600.0),
    })
    .unwrap();

    let mut ports = PortSlots::from_declarations(wh.ports());
    wh.update_control(&env);
    wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // DR offset is applied additively: effective_setpoint = setpoint_c + dr_offset
    // setpoint_c is still 50 (no ramp target change), dr_offset = -10 → effective = 40
    // Tank is at ~50, above effective setpoint 40 → element should be OFF
    let upper_power = wh.telemetry().get("upper_element_power_w").unwrap_or(-1.0);
    assert_eq!(
        upper_power, 0.0,
        "DR offset should bypass ramp and immediately lower effective setpoint"
    );
}

/// TMV reduces draw volume when tank is above fixture delivery temperature.
/// A 52°C tank with 15°C mains and 40.6°C fixture temp means only a fraction
/// of the requested flow is drawn from the tank as hot water.
#[test]
fn tmv_reduces_draw_volume_for_hot_tank() {
    let env = make_env(21.0);
    let fixture_temp_c = 40.6_f64;
    let _mains_temp_c = 15.0_f64;
    let tank_temp_c = 52.0_f64;

    let cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: Some(1e-6),
            setpoint_c: Some(tank_temp_c),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(tank_temp_c),
            tank_nodes: Some(1),
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.1),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: Some(fixture_temp_c),
            hot_draw_temp_c: None,
            branch_circuit: None,
        },
    )
    .unwrap();

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());
    wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // With TMV: outlet_est = 52 > fixture_temp 40.6 → vol_ratio = (40.6 - 15) / (52 - 15) ≈ 0.692
    // So less hot water is drawn from the tank. The tank should cool less than if
    // the full draw volume were taken.
    let tank_temp_after = wh
        .telemetry()
        .get("tank_avg_temp_c")
        .expect("tank_avg_temp_c");
    // With TMV reducing the actual draw, tank should stay warmer than if full draw happened.
    // The full draw of 0.1 kg/s for 60s = 6 kg = 0.006 m³ would cool significantly.
    // TMV ratio ~0.692 means only ~4.2 kg drawn instead of 6 kg.
    assert!(
        tank_temp_after > 49.0,
        "TMV should reduce draw; tank temp {tank_temp_after:.2} should stay above 49°C"
    );
}

/// When tank temperature is below fixture delivery temp, TMV draws full volume
/// and reports unmet load.
#[test]
fn tmv_unmet_load_when_tank_cold() {
    let env = make_env(21.0);
    let fixture_temp_c = 40.6_f64;
    let tank_temp_c = 30.0_f64;

    let cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: Some(1e-6),
            setpoint_c: Some(52.0),
            deadband_c: Some(2.0),
            max_tank_temp_c: Some(300.0),
            initial_tank_temp_c: Some(tank_temp_c),
            tank_nodes: Some(1),
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: Some(0.1),
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: Some(fixture_temp_c),
            hot_draw_temp_c: None,
            branch_circuit: None,
        },
    )
    .unwrap();

    let mut wh = ResistanceWH::new(cfg.clone());
    wh.init(&cfg, &env).unwrap();
    let mut ports = PortSlots::from_declarations(wh.ports());
    wh.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // Tank at 30°C < fixture 40.6°C → full draw volume used, unmet load > 0.
    let unmet = wh
        .telemetry()
        .get("unmet_load_w")
        .expect("unmet_load_w telemetry");
    assert!(
        unmet > 0.0,
        "cold tank should report unmet load, got {unmet:.2}"
    );
}

// ── Runtime UsageMultiplier across all 5 water heater models ─────────────────

/// A constant [kg/s] appliance draw source expressed as a shape the typed
/// config's JSON payload serializes cleanly (a daily profile with every
/// hour at the value and unit month/max scaling).
fn constant_draw_source(value: f64) -> ScheduleSourceConfig {
    ScheduleSourceConfig::DailyProfile {
        weekday: [value; 24],
        weekend: [value; 24],
        month_multipliers: [1.0; 12],
        max_value: 1.0,
    }
}

fn noisy_schedule_source(value: f64, seed: u8) -> ScheduleSourceConfig {
    ScheduleSourceConfig::TimeWindows {
        windows: vec![TimeWindow::with_noise(
            DayFilter::Any,
            0,
            1440,
            value,
            DistributionKind::LogNormal {
                mu: 0.0,
                sigma: 0.5,
            },
            Some(0.0),
            None,
        )],
        default: Some(value),
        seed: Some([seed; 32]),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WhKind {
    HeatPump,
    Resistance,
    Gas,
    Tankless,
    Indirect,
}

const ALL_WH_KINDS: [WhKind; 5] = [
    WhKind::HeatPump,
    WhKind::Resistance,
    WhKind::Gas,
    WhKind::Tankless,
    WhKind::Indirect,
];

impl WhKind {
    fn label(self) -> &'static str {
        match self {
            Self::HeatPump => "HeatPumpWH",
            Self::Resistance => "ResistanceWH",
            Self::Gas => "GasWH",
            Self::Tankless => "TanklessWH",
            Self::Indirect => "IndirectTank",
        }
    }

    fn default_temperature_c(self) -> f64 {
        if self == Self::Tankless { 15.0 } else { 40.0 }
    }

    fn default_setpoint_c(self) -> f64 {
        if self == Self::Tankless { 60.0 } else { 80.0 }
    }

    /// Build a typed config for this model. `temperature_c` is the tank's
    /// initial temperature for storage models and the inlet temperature for
    /// the tankless model.
    fn config(
        self,
        fixture_kg_s: f64,
        appliance_kg_s: f64,
        temperature_c: f64,
        setpoint_c: f64,
    ) -> EquipmentConfig {
        match self {
            Self::Resistance => {
                let base = resistance_config(setpoint_c, 2.0, temperature_c, fixture_kg_s)
                    .typed::<ElectricResistanceWaterHeaterConfig>()
                    .expect("resistance typed config");
                EquipmentConfig::from_typed(
                    "RWH".to_string(),
                    "Resistance Water Heater".to_string(),
                    ElectricResistanceWaterHeaterConfig {
                        ua_w_per_k: Some(1e-6),
                        tank_nodes: Some(1),
                        appliance_draw_flow_rate_source: Some(constant_draw_source(appliance_kg_s)),
                        fixture_delivery_temp_c: Some(90.0),
                        hot_draw_temp_c: Some(90.0),
                        ..base
                    },
                )
                .expect("resistance config")
            }
            Self::Gas => {
                let base = gas_config(setpoint_c, 2.0, temperature_c, fixture_kg_s)
                    .typed::<GasWaterHeaterConfig>()
                    .expect("gas typed config");
                EquipmentConfig::from_typed(
                    "GWH".to_string(),
                    "Gas Water Heater".to_string(),
                    GasWaterHeaterConfig {
                        ua_w_per_k: Some(1e-6),
                        tank_nodes: Some(1),
                        appliance_draw_flow_rate_source: Some(constant_draw_source(appliance_kg_s)),
                        fixture_delivery_temp_c: Some(90.0),
                        hot_draw_temp_c: Some(90.0),
                        ..base
                    },
                )
                .expect("gas config")
            }
            Self::Tankless => EquipmentConfig::from_typed(
                "TWH".to_string(),
                "Tankless Water Heater".to_string(),
                TanklessWaterHeaterConfig {
                    equipment_id: None,
                    zone_id: Some(1),
                    loop_id: Some(1),
                    fuel_type: FuelType::Electric,
                    energy_factor: Some(1.0),
                    uniform_energy_factor: None,
                    heating_capacity_w: Some(20_000.0),
                    setpoint_c: Some(setpoint_c),
                    fixture_delivery_temp_c: Some(90.0),
                    parasitic_power_w: Some(0.0),
                    performance_adjustment: Some(1.0),
                    inlet_temp_c: Some(temperature_c),
                    draw_flow_rate_kg_s: Some(fixture_kg_s),
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: Some(constant_draw_source(appliance_kg_s)),
                    avg_water_draw_l_per_day: None,
                    zone_type: None,
                    min_flow_kg_s: None,
                    min_flow_gpm: None,
                },
            )
            .expect("tankless config"),
            Self::HeatPump => EquipmentConfig::from_typed(
                "HPWH".to_string(),
                "Heat Pump Water Heater".to_string(),
                HeatPumpWaterHeaterConfig {
                    equipment_id: None,
                    zone_id: Some(1),
                    loop_id: Some(1),
                    tank_volume_m3: None,
                    tank_height_m: None,
                    cop: Some(2.5),
                    backup_element_power_w: Some(4_500.0),
                    ua_w_per_k: Some(1e-6),
                    setpoint_c: Some(setpoint_c),
                    deadband_c: Some(2.0),
                    max_tank_temp_c: Some(300.0),
                    initial_tank_temp_c: Some(temperature_c),
                    tank_nodes: Some(1),
                    tempering_valve_setpoint_c: Some(90.0),
                    avg_water_draw_l_per_day: None,
                    draw_flow_rate_kg_s: Some(fixture_kg_s),
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: Some(constant_draw_source(appliance_kg_s)),
                    compressor_power_w: Some(1_200.0),
                    backup_enable_offset_c: Some(13.0),
                    min_ambient_temp_c: None,
                    max_ambient_temp_c: None,
                    min_on_time_s: Some(0.0),
                    min_off_time_s: Some(0.0),
                    hp_only_mode: Some(false),
                    element_hp_control_mode: None,
                    fan_power_w: Some(35.0),
                    parasitic_power_w: Some(1.0),
                    backup_efficiency: Some(1.0),
                    shr: Some(0.88),
                    lost_heat_fraction: Some(0.0),
                    wall_heat_fraction: Some(0.0),
                    capacity_biquadratic_coeffs: None,
                    cop_biquadratic_coeffs: None,
                    cop_curve_is_normalized: None,
                    performance_adjustment: Some(1.0),
                    zone_type: Some("conditioned".to_string()),
                    first_hour_rating_m3: None,
                    jacket_r_value_m2_k_w: None,
                    fixture_delivery_temp_c: Some(90.0),
                    low_power_hpwh: None,
                    uniform_energy_factor: None,
                },
            )
            .expect("hpwh config"),
            Self::Indirect => EquipmentConfig::from_typed(
                "IHWH".to_string(),
                "Indirect Tank".to_string(),
                IndirectTankConfig {
                    equipment_id: None,
                    zone_id: Some(1),
                    boiler_loop_id: Some(3),
                    tank_volume_m3: None,
                    tank_height_m: None,
                    ua_w_per_k: Some(1e-6),
                    hx_ua_w_per_k: Some(150.0),
                    setpoint_c: Some(setpoint_c),
                    deadband_c: Some(2.0),
                    max_tank_temp_c: Some(300.0),
                    initial_tank_temp_c: Some(temperature_c),
                    tank_nodes: Some(1),
                    draw_flow_rate_kg_s: Some(fixture_kg_s),
                    avg_water_draw_l_per_day: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: Some(constant_draw_source(appliance_kg_s)),
                    performance_adjustment: Some(0.92),
                    zone_type: Some("conditioned".to_string()),
                    first_hour_rating_m3: Some(0.2),
                    jacket_r_value_m2_k_w: None,
                    fixture_delivery_temp_c: Some(90.0),
                    hot_draw_temp_c: Some(90.0),
                    boiler_loop_flow_rate_kg_s: Some(0.3),
                },
            )
            .expect("indirect config"),
        }
    }

    fn build(self, cfg: &EquipmentConfig, env: &EnvironmentState) -> Box<dyn Equipment> {
        let mut wh: Box<dyn Equipment> = match self {
            Self::HeatPump => Box::new(HeatPumpWH::new(cfg.clone())),
            Self::Resistance => Box::new(ResistanceWH::new(cfg.clone())),
            Self::Gas => Box::new(GasWH::new(cfg.clone())),
            Self::Tankless => Box::new(TanklessWH::new(cfg.clone())),
            Self::Indirect => Box::new(IndirectTank::new(cfg.clone())),
        };
        wh.init(cfg, env).expect("water heater init");
        wh
    }

    fn heating_component_w(self, wh: &dyn Equipment) -> f64 {
        match self {
            Self::HeatPump => {
                wh.telemetry().get(tk::COMPRESSOR_POWER_W).unwrap_or(0.0)
                    + wh.telemetry()
                        .get(tk::BACKUP_ELEMENT_POWER_W)
                        .unwrap_or(0.0)
            }
            Self::Resistance | Self::Indirect => {
                wh.telemetry().get(tk::ELECTRIC_POWER_W).unwrap_or(0.0)
            }
            Self::Gas => wh.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(0.0),
            Self::Tankless => wh.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0),
        }
    }
}

fn fresh_ports(kind: WhKind, wh: &dyn Equipment) -> PortSlots {
    let mut ports = PortSlots::from_declarations(wh.ports());
    prime_ports(kind, &mut ports, None);
    ports
}

fn prime_ports(kind: WhKind, ports: &mut PortSlots, boiler_supply_c: Option<f64>) {
    ports.zero();
    if kind == WhKind::Indirect
        && let Some(supply_c) = boiler_supply_c
    {
        for acc in &mut ports.fluid {
            if acc.loop_id == hares_types::LoopId(3) {
                acc.mean_supply_temp_c = supply_c;
            }
        }
    }
}

fn step_wh_kind(
    kind: WhKind,
    wh: &mut dyn Equipment,
    env: &EnvironmentState,
    ports: &mut PortSlots,
    dt_s: u64,
    boiler_supply_c: Option<f64>,
) {
    prime_ports(kind, ports, boiler_supply_c);
    wh.step(env, Duration::from_secs(dt_s), ports)
        .unwrap_or_else(|err| panic!("{} step failed: {err}", kind.label()));
}

fn dhw_fluid_flow(kind: WhKind, ports: &PortSlots) -> Option<f64> {
    match kind {
        // The tankless model declares the DHW port but emits no fluid
        // contribution, so its draw flow is observed through telemetry.
        WhKind::Tankless => None,
        WhKind::Indirect => ports
            .fluid
            .iter()
            .find(|f| f.loop_id == DHW_DEMAND_LOOP)
            .map(|f| f.total_flow_kg_s),
        WhKind::HeatPump | WhKind::Resistance | WhKind::Gas => ports
            .fluid
            .iter()
            .find(|f| f.loop_id == hares_types::LoopId(1))
            .map(|f| f.total_flow_kg_s),
    }
}

fn assert_ports_bitwise_equal(kind: WhKind, a: &PortSlots, b: &PortSlots) {
    assert_eq!(
        a.electrical.load_power_w.to_bits(),
        b.electrical.load_power_w.to_bits(),
        "{}: electrical load power must be bitwise identical",
        kind.label()
    );
    assert_eq!(
        a.electrical.reactive_power_var.to_bits(),
        b.electrical.reactive_power_var.to_bits(),
        "{}: reactive power must be bitwise identical",
        kind.label()
    );
    assert_eq!(a.fluid.len(), b.fluid.len());
    for (fa, fb) in a.fluid.iter().zip(&b.fluid) {
        assert_eq!(
            fa.total_flow_kg_s.to_bits(),
            fb.total_flow_kg_s.to_bits(),
            "{}: fluid flow must be bitwise identical",
            kind.label()
        );
        assert_eq!(
            fa.mean_supply_temp_c.to_bits(),
            fb.mean_supply_temp_c.to_bits(),
            "{}: fluid supply temperature must be bitwise identical",
            kind.label()
        );
        assert_eq!(
            fa.mean_return_temp_c.to_bits(),
            fb.mean_return_temp_c.to_bits(),
            "{}: fluid return temperature must be bitwise identical",
            kind.label()
        );
        assert_eq!(
            fa.total_thermal_power_w.to_bits(),
            fb.total_thermal_power_w.to_bits(),
            "{}: fluid thermal power must be bitwise identical",
            kind.label()
        );
    }
    for (ta, tb) in a.thermal.iter().zip(&b.thermal) {
        for (label, x, y) in [
            ("sensible", ta.sensible_gain_w, tb.sensible_gain_w),
            ("radiant", ta.radiant_gain_w, tb.radiant_gain_w),
            ("latent", ta.latent_gain_w, tb.latent_gain_w),
            ("shortwave", ta.shortwave_gain_w, tb.shortwave_gain_w),
        ] {
            assert_eq!(
                x.to_bits(),
                y.to_bits(),
                "{}: {label} thermal gain must be bitwise identical",
                kind.label()
            );
        }
    }
    for fuel in [
        FuelType::Electric,
        FuelType::Gas,
        FuelType::Propane,
        FuelType::Oil,
        FuelType::Wood,
        FuelType::Coal,
        FuelType::WoodPellet,
    ] {
        assert_eq!(
            a.fuel.get(fuel).to_bits(),
            b.fuel.get(fuel).to_bits(),
            "{}: {fuel:?} fuel consumption must be bitwise identical",
            kind.label()
        );
    }
}

fn assert_ports_have_no_contributions(kind: WhKind, ports: &PortSlots) {
    assert_eq!(
        ports.electrical.load_power_w.to_bits(),
        0.0_f64.to_bits(),
        "{}: failed step wrote electrical power",
        kind.label()
    );
    assert_eq!(
        ports.electrical.reactive_power_var.to_bits(),
        0.0_f64.to_bits(),
        "{}: failed step wrote reactive power",
        kind.label()
    );
    for fuel in [
        FuelType::Electric,
        FuelType::Gas,
        FuelType::Propane,
        FuelType::Oil,
        FuelType::Wood,
        FuelType::Coal,
        FuelType::WoodPellet,
    ] {
        assert_eq!(
            ports.fuel.get(fuel).to_bits(),
            0.0_f64.to_bits(),
            "{}: failed step wrote {fuel:?} fuel",
            kind.label()
        );
    }
    for fluid in &ports.fluid {
        assert_eq!(
            fluid.total_flow_kg_s.to_bits(),
            0.0_f64.to_bits(),
            "{}: failed step wrote fluid flow",
            kind.label()
        );
        assert_eq!(
            fluid.total_thermal_power_w.to_bits(),
            0.0_f64.to_bits(),
            "{}: failed step wrote fluid thermal power",
            kind.label()
        );
    }
    for thermal in &ports.thermal {
        assert_eq!(
            thermal.sensible_gain_w.to_bits(),
            0.0_f64.to_bits(),
            "{}: failed step wrote sensible thermal gain",
            kind.label()
        );
        assert_eq!(
            thermal.latent_gain_w.to_bits(),
            0.0_f64.to_bits(),
            "{}: failed step wrote latent thermal gain",
            kind.label()
        );
    }
}

fn assert_step_fails_closed_before_state_or_ports(
    kind: WhKind,
    cfg: &EquipmentConfig,
    expected_error_fragment: &str,
    mode_override_off: bool,
    mains_temp_c: f64,
) {
    let mut env = make_env(21.0);
    env.weather.mains_temp_c = mains_temp_c;
    let mut wh = kind.build(cfg, &env);
    if mode_override_off {
        wh.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .expect("ModeOverride Off");
    }
    let mut ports = fresh_ports(kind, wh.as_ref());
    prime_ports(kind, &mut ports, None);
    let before = wh
        .save_state()
        .unwrap_or_else(|err| panic!("{}: save_state failed: {err}", kind.label()));

    let err = match wh.step(&env, Duration::from_secs(60), &mut ports) {
        Ok(()) => panic!(
            "{}: non-finite draw-derived quantity must fail closed",
            kind.label()
        ),
        Err(err) => err,
    };
    let message = err.to_string().to_lowercase();
    assert!(
        message.contains(expected_error_fragment),
        "{}: expected error containing '{expected_error_fragment}', got: {message}",
        kind.label()
    );
    let after = wh
        .save_state()
        .unwrap_or_else(|err| panic!("{}: save_state failed: {err}", kind.label()));
    assert_eq!(
        before,
        after,
        "{}: a failed step must not mutate checkpointed state",
        kind.label()
    );
    assert_ports_have_no_contributions(kind, &ports);
}

#[test]
fn water_heaters_advertise_usage_multiplier_and_water_heater_group() {
    for kind in ALL_WH_KINDS {
        let cfg = kind.config(
            0.02,
            0.0,
            kind.default_temperature_c(),
            kind.default_setpoint_c(),
        );
        let env = make_env(21.0);
        let mut wh = kind.build(&cfg, &env);
        assert!(
            wh.descriptor()
                .control_capabilities
                .contains(ControlCapabilities::USAGE_MULTIPLIER),
            "{}: must advertise USAGE_MULTIPLIER",
            kind.label()
        );
        assert_eq!(
            wh.usage_group(),
            Some(UsageGroup::WaterHeaters),
            "{}: must return UsageGroup::WaterHeaters",
            kind.label()
        );
        wh.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .expect("UsageMultiplier(2.0) is valid");
        for bad in [-0.5, f64::NAN, f64::INFINITY] {
            assert!(
                wh.apply_control(&ControlSignal::UsageMultiplier { multiplier: bad })
                    .is_err(),
                "{}: UsageMultiplier({bad}) must be rejected",
                kind.label()
            );
            assert!(
                wh.apply_control_unchecked(&ControlSignal::UsageMultiplier { multiplier: bad })
                    .is_err(),
                "{}: UsageMultiplier({bad}) must be rejected on the unchecked path too",
                kind.label()
            );
        }
    }
}

#[test]
fn water_heater_usage_multiplier_passes_through_at_one_bitwise() {
    let env = make_env(21.0);
    for kind in ALL_WH_KINDS {
        let cfg = kind.config(
            0.02,
            0.01,
            kind.default_temperature_c(),
            kind.default_setpoint_c(),
        );
        let mut baseline = kind.build(&cfg, &env);
        let mut explicit = kind.build(&cfg, &env);
        explicit
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 1.0 })
            .expect("UsageMultiplier(1.0) is valid");
        let mut base_ports = fresh_ports(kind, baseline.as_ref());
        let mut explicit_ports = fresh_ports(kind, explicit.as_ref());
        step_wh_kind(
            kind,
            baseline.as_mut(),
            &env,
            &mut base_ports,
            60,
            Some(70.0),
        );
        step_wh_kind(
            kind,
            explicit.as_mut(),
            &env,
            &mut explicit_ports,
            60,
            Some(70.0),
        );
        assert_eq!(
            baseline.save_state().expect("baseline state"),
            explicit.save_state().expect("explicit state"),
            "{}: UsageMultiplier(1.0) must leave the checkpointed state bitwise identical",
            kind.label()
        );
        assert_ports_bitwise_equal(kind, &base_ports, &explicit_ports);
    }
}

#[test]
fn water_heater_usage_multiplier_scales_fixture_and_appliance_draws() {
    let env = make_env(21.0);
    for kind in ALL_WH_KINDS {
        let fixture = 0.02_f64;
        let appliance = 0.01_f64;
        let total = fixture + appliance;
        for multiplier in [0.0_f64, 0.5, 2.0] {
            let cfg = kind.config(
                fixture,
                appliance,
                kind.default_temperature_c(),
                kind.default_setpoint_c(),
            );
            let mut wh = kind.build(&cfg, &env);
            wh.apply_control(&ControlSignal::UsageMultiplier { multiplier })
                .expect("usage multiplier applies");
            let mut ports = fresh_ports(kind, wh.as_ref());
            step_wh_kind(kind, wh.as_mut(), &env, &mut ports, 60, Some(70.0));
            let expected_draw = total * multiplier;
            let draw = wh
                .telemetry()
                .get(tk::DRAW_FLOW_RATE_KG_S)
                .expect("draw telemetry");
            assert!(
                (draw - expected_draw).abs() <= 1e-12,
                "{}: multiplier {multiplier} must scale the draw to {expected_draw} kg/s, got {draw}",
                kind.label()
            );
            if let Some(flow) = dhw_fluid_flow(kind, &ports) {
                if multiplier == 0.0 {
                    assert_eq!(
                        flow.to_bits(),
                        0.0_f64.to_bits(),
                        "{}: zero multiplier must write no fluid flow",
                        kind.label()
                    );
                } else {
                    assert!(
                        (flow - expected_draw).abs() <= 1e-12,
                        "{}: multiplier {multiplier} must put {expected_draw} kg/s on the DHW fluid port, got {flow}",
                        kind.label()
                    );
                }
            }
        }
    }
}

#[test]
fn water_heater_usage_multiplier_and_load_fraction_scale_orthogonally() {
    let env = make_env(21.0);
    for kind in ALL_WH_KINDS {
        // The tankless unit is capacity-limited at baseline so its heating
        // duty (capacity x load fraction) is observable independently of the
        // scaled hot-side demand.
        let (fixture, appliance) = if kind == WhKind::Tankless {
            (1.0, 0.01)
        } else {
            (0.02, 0.01)
        };
        let cfg = kind.config(
            fixture,
            appliance,
            kind.default_temperature_c(),
            kind.default_setpoint_c(),
        );

        let mut baseline = kind.build(&cfg, &env);
        let mut base_ports = fresh_ports(kind, baseline.as_ref());
        step_wh_kind(
            kind,
            baseline.as_mut(),
            &env,
            &mut base_ports,
            60,
            Some(70.0),
        );
        let base_draw = baseline
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");
        let base_heat = kind.heating_component_w(baseline.as_ref());
        assert!(
            base_heat > 0.0,
            "{}: baseline must be heating for the orthogonality check; got {base_heat}",
            kind.label()
        );

        let mut combined = kind.build(&cfg, &env);
        combined
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .expect("UsageMultiplier applies");
        combined
            .apply_control(&ControlSignal::LoadFraction { fraction: 0.5 })
            .expect("LoadFraction applies");
        let mut combined_ports = fresh_ports(kind, combined.as_ref());
        step_wh_kind(
            kind,
            combined.as_mut(),
            &env,
            &mut combined_ports,
            60,
            Some(70.0),
        );
        let combined_draw = combined
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");
        assert!(
            (combined_draw - 2.0 * base_draw).abs() <= 1e-12,
            "{}: UsageMultiplier(2.0) must double the draw even with LoadFraction(0.5); got {combined_draw} from {base_draw}",
            kind.label()
        );
        let combined_heat = kind.heating_component_w(combined.as_ref());
        assert!(
            (combined_heat - 0.5 * base_heat).abs() <= 1e-9 * base_heat.abs().max(1.0),
            "{}: LoadFraction(0.5) must halve heating duty even with UsageMultiplier(2.0); got {combined_heat} from {base_heat}",
            kind.label()
        );
    }
}

#[test]
fn water_heater_scaled_draws_close_thermal_and_fluid_energy_balance() {
    let env = make_env(21.0);
    let dt_s = 60.0_f64;
    for kind in ALL_WH_KINDS {
        for multiplier in [0.0_f64, 0.5, 2.0] {
            let (fixture, appliance, temperature, setpoint) = if kind == WhKind::Tankless {
                (0.02, 0.01, 15.0, 60.0)
            } else {
                (0.02, 0.01, 45.0, 45.0)
            };
            let cfg = kind.config(fixture, appliance, temperature, setpoint);
            let mut wh = kind.build(&cfg, &env);
            if kind != WhKind::Tankless {
                wh.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                })
                .expect("ModeOverride Off");
            }
            wh.apply_control(&ControlSignal::UsageMultiplier { multiplier })
                .expect("usage multiplier applies");
            let mut ports = fresh_ports(kind, wh.as_ref());
            let stored_before = wh.stored_energy_j();
            step_wh_kind(kind, wh.as_mut(), &env, &mut ports, 60, None);
            let draw = wh
                .telemetry()
                .get(tk::DRAW_FLOW_RATE_KG_S)
                .expect("draw telemetry");
            let expected_flow = (fixture + appliance) * multiplier;
            assert!(
                (draw - expected_flow).abs() <= 1e-12,
                "{}: multiplier {multiplier} draw {draw} must equal {expected_flow}",
                kind.label()
            );
            if let Some(flow) = dhw_fluid_flow(kind, &ports) {
                assert!(
                    (flow - expected_flow).abs() <= 1e-12,
                    "{}: multiplier {multiplier} fluid flow {flow} must equal the drawn mass flow {expected_flow}",
                    kind.label()
                );
            }

            if kind == WhKind::Tankless {
                let demand_w = expected_flow * CP_LIQUID_WATER_J_KG_K * (setpoint - temperature);
                let thermal_w = wh.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);
                assert!(
                    (thermal_w - demand_w).abs() <= 1e-6 * demand_w.abs().max(1.0),
                    "{}: multiplier {multiplier} thermal output {thermal_w} W must close on the hot-side demand {demand_w} W",
                    kind.label()
                );
                let delivered_j = thermal_w * dt_s;
                let electric_j = ports.electrical.load_power_w * dt_s;
                assert!(
                    (electric_j - delivered_j).abs() <= 1e-6 * delivered_j.abs().max(1.0),
                    "{}: multiplier {multiplier} electric input {electric_j} J must equal delivered thermal energy {delivered_j} J",
                    kind.label()
                );
                continue;
            }

            let stored_after = wh
                .stored_energy_j()
                .expect("storage model exposes stored energy");
            let delta_stored_j = stored_after - stored_before.unwrap();
            if multiplier == 0.0 {
                assert!(
                    delta_stored_j.abs() <= 0.05,
                    "{}: zero multiplier must leave stored energy unchanged apart from standby loss, delta {delta_stored_j} J",
                    kind.label()
                );
            } else {
                let mains_c = env.weather.mains_temp_c;
                let rho_initial = water_density_kg_m3(temperature);
                let draw_volume_m3 = expected_flow * dt_s / rho_initial;
                let expected_delta_j = draw_volume_m3
                    * CP_LIQUID_WATER_J_KG_K
                    * (water_density_kg_m3(mains_c) * mains_c - rho_initial * temperature);
                assert!(
                    (delta_stored_j - expected_delta_j).abs()
                        <= 0.03 * expected_delta_j.abs().max(1.0),
                    "{}: multiplier {multiplier} tank energy change {delta_stored_j} J must equal the fluid draw balance {expected_delta_j} J",
                    kind.label()
                );
            }
        }
    }
}

#[test]
fn water_heater_checkpoint_round_trip_at_bumped_versions_restores_multiplier_and_clears_transients()
{
    assert_eq!(HeatPumpWH::checkpoint_version(), 7);
    assert_eq!(ResistanceWH::checkpoint_version(), 4);
    assert_eq!(GasWH::checkpoint_version(), 4);
    assert_eq!(TanklessWH::checkpoint_version(), 4);
    assert_eq!(IndirectTank::checkpoint_version(), 3);
    let tank = StratifiedTank::new(StratifiedTankConfig {
        n_nodes: 2,
        height_m: 1.2,
        diameter_m: 0.5,
        ua_w_per_k: 2.0,
        conductivity_w_m_k: 0.6,
        initial_temp_c: 50.0,
        element_nodes: [None, None],
        node_volumes_m3: None,
        ua_end_cap_w_per_k: None,
    })
    .expect("stratified tank");
    let tank_state = tank.save_state().expect("tank checkpoint");
    assert_eq!(
        u32::from_le_bytes(tank_state[..4].try_into().expect("version prefix")),
        1,
        "StratifiedTank checkpoint version must stay 1"
    );

    let env = make_env(21.0);
    for kind in ALL_WH_KINDS {
        let cfg = kind.config(
            0.02,
            0.01,
            kind.default_temperature_c(),
            kind.default_setpoint_c(),
        );
        let mut original = kind.build(&cfg, &env);
        original
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .expect("usage multiplier applies");
        let saved = original.save_state().expect("saved checkpoint");

        let mut clean = kind.build(&cfg, &env);
        clean.load_state(&saved).expect("clean restore");
        let mut dirty = kind.build(&cfg, &env);
        dirty
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .expect("usage multiplier applies");
        dirty
            .apply_control(&ControlSignal::LoadFraction { fraction: 0.5 })
            .expect("LoadFraction applies");
        if kind == WhKind::Tankless {
            dirty
                .apply_control(&ControlSignal::PowerLimit {
                    max_power_w: 1_000.0,
                    ramp_rate_w_per_s: None,
                })
                .expect("PowerLimit applies");
        }
        dirty.load_state(&saved).expect("dirty restore");

        let mut clean_ports = fresh_ports(kind, clean.as_ref());
        let mut dirty_ports = fresh_ports(kind, dirty.as_ref());
        step_wh_kind(kind, clean.as_mut(), &env, &mut clean_ports, 60, Some(70.0));
        step_wh_kind(kind, dirty.as_mut(), &env, &mut dirty_ports, 60, Some(70.0));
        assert_eq!(
            clean.save_state().expect("clean state"),
            dirty.save_state().expect("dirty state"),
            "{}: restored step must match and clear pre-existing transient controls",
            kind.label()
        );
        assert_ports_bitwise_equal(kind, &clean_ports, &dirty_ports);
        let expected_draw = (0.02 + 0.01) * 2.0;
        let restored_draw = dirty
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");
        assert!(
            (restored_draw - expected_draw).abs() <= 1e-12,
            "{}: checkpoint must restore the latched multiplier 2.0, got draw {restored_draw}",
            kind.label()
        );
    }
}

#[test]
fn water_heater_runtime_usage_multiplier_lifecycle_matches_init_and_reset_rules() {
    let env = make_env(21.0);
    for kind in ALL_WH_KINDS {
        let cfg = kind.config(
            0.02,
            0.01,
            kind.default_temperature_c(),
            kind.default_setpoint_c(),
        );
        let mut wh = kind.build(&cfg, &env);
        let mut ports = fresh_ports(kind, wh.as_ref());
        step_wh_kind(kind, wh.as_mut(), &env, &mut ports, 60, Some(70.0));
        let baseline_draw = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");

        wh.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .expect("usage multiplier applies");
        let mut ports = fresh_ports(kind, wh.as_ref());
        step_wh_kind(kind, wh.as_mut(), &env, &mut ports, 60, Some(70.0));
        let doubled_draw = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");
        assert!(
            (doubled_draw - 2.0 * baseline_draw).abs() <= 1e-12,
            "{}: latched multiplier must survive the previous step",
            kind.label()
        );

        let mut ports = fresh_ports(kind, wh.as_ref());
        step_wh_kind(kind, wh.as_mut(), &env, &mut ports, 60, Some(70.0));
        let held_draw = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");
        assert_eq!(
            held_draw.to_bits(),
            doubled_draw.to_bits(),
            "{}: a no-action step must preserve the latched multiplier",
            kind.label()
        );

        wh.reset_stochastic_state();
        let mut ports = fresh_ports(kind, wh.as_ref());
        step_wh_kind(kind, wh.as_mut(), &env, &mut ports, 60, Some(70.0));
        let after_reset_draw = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");
        assert!(
            (after_reset_draw - 2.0 * baseline_draw).abs() <= 1e-12,
            "{}: reset_stochastic_state must preserve the latched multiplier",
            kind.label()
        );

        wh.init(&cfg, &env).expect("re-init");
        let mut ports = fresh_ports(kind, wh.as_ref());
        step_wh_kind(kind, wh.as_mut(), &env, &mut ports, 60, Some(70.0));
        let after_init_draw = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw telemetry");
        assert!(
            (after_init_draw - baseline_draw).abs() <= 1e-12,
            "{}: full init must reset the runtime usage multiplier to 1.0",
            kind.label()
        );
    }
}

#[test]
fn water_heater_overflowing_scaled_or_summed_draw_fails_closed() {
    for kind in ALL_WH_KINDS {
        let sum_cfg = kind.config(f64::MAX, f64::MAX, 60.0, 60.0);
        assert_step_fails_closed_before_state_or_ports(kind, &sum_cfg, "non-finite", true, 15.0);
    }
}

#[test]
fn water_heater_non_finite_draw_conversion_fails_closed() {
    for kind in ALL_WH_KINDS {
        let cfg = kind.config(1e-10, 0.0, 1e308, 60.0);
        let mains_temp_c = if kind == WhKind::Tankless {
            1e308
        } else {
            15.0
        };
        assert_step_fails_closed_before_state_or_ports(
            kind,
            &cfg,
            "non-finite",
            true,
            mains_temp_c,
        );
    }
}

#[test]
fn water_heater_overflowing_draw_volume_fails_closed() {
    for kind in ALL_WH_KINDS {
        // The tankless fixture draw is fully cold-diluted when the inlet sits
        // at the fixture delivery temperature, keeping its hot-side demand
        // finite while the volumetric draw overflows; storage models hold the
        // tank at the setpoint with no hot-side demand term.
        let (temperature, setpoint) = if kind == WhKind::Tankless {
            (90.0, 60.0)
        } else {
            (60.0, 60.0)
        };
        let cfg = kind.config(1e307, 0.0, temperature, setpoint);
        let mains_temp_c = if kind == WhKind::Tankless { 90.0 } else { 15.0 };
        assert_step_fails_closed_before_state_or_ports(
            kind,
            &cfg,
            "draw volume",
            true,
            mains_temp_c,
        );
    }
}

#[test]
fn storage_overflowing_draw_fails_before_control_state_mutation() {
    for kind in [WhKind::Resistance, WhKind::Gas, WhKind::Indirect] {
        let cfg = kind.config(f64::MAX, f64::MAX, 40.0, 80.0);
        assert_step_fails_closed_before_state_or_ports(kind, &cfg, "non-finite", false, 15.0);
    }
}

#[test]
fn storage_draw_volume_validation_is_atomic_at_density_boundary() {
    let rho_pre = water_density_kg_m3(60.0);
    let rho_post = water_density_kg_m3(90.0);
    let fixture_kg_s = f64::MAX / 60_000.0 * rho_pre / 1.005;
    let pre_step_volume_l = fixture_kg_s * 60.0 / rho_pre * 1000.0;
    let post_step_volume_l = fixture_kg_s * 60.0 / rho_post * 1000.0;
    assert!(pre_step_volume_l.is_finite());
    assert!(!post_step_volume_l.is_finite());

    for kind in [
        WhKind::HeatPump,
        WhKind::Resistance,
        WhKind::Gas,
        WhKind::Indirect,
    ] {
        let cfg = kind.config(fixture_kg_s, 0.0, 60.0, 60.0);
        let mut env = make_env(21.0);
        env.weather.mains_temp_c = 90.0;
        let mut wh = kind.build(&cfg, &env);
        wh.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .expect("ModeOverride Off");
        let mut ports = fresh_ports(kind, wh.as_ref());
        let before = wh.save_state().expect("pre-step checkpoint");
        match wh.step(&env, Duration::from_secs(60), &mut ports) {
            Ok(()) => {
                assert_eq!(
                    wh.telemetry().get(tk::DRAW_FLOW_RATE_KG_S),
                    Some(fixture_kg_s),
                    "{}: a completed step must publish the validated draw",
                    kind.label()
                );
                let top_temp_c = wh
                    .telemetry()
                    .get("tank_node_0_c")
                    .expect("storage tank publishes its top-node temperature");
                let observer_volume_l =
                    fixture_kg_s * 60.0 / water_density_kg_m3(top_temp_c) * 1000.0;
                assert!(
                    observer_volume_l.is_finite(),
                    "{}: a completed step must not accumulate a non-finite observer volume",
                    kind.label()
                );
            }
            Err(err) => {
                assert!(
                    err.to_string().to_lowercase().contains("draw volume"),
                    "{}: rejection must identify the draw-volume boundary: {err}",
                    kind.label()
                );
                let after = wh.save_state().expect("post-error checkpoint");
                assert_eq!(
                    before,
                    after,
                    "{}: a rejected step must not mutate checkpointed state",
                    kind.label()
                );
                assert_ports_have_no_contributions(kind, &ports);
            }
        }
    }
}

#[test]
fn tankless_hot_side_demand_overflow_fails_closed() {
    let cfg = WhKind::Tankless.config(1e305, 0.0, 15.0, 60.0);
    assert_step_fails_closed_before_state_or_ports(
        WhKind::Tankless,
        &cfg,
        "hot-side demand",
        true,
        15.0,
    );
}

#[test]
fn water_heater_draw_tracker_accumulation_overflow_fails_before_state_or_ports() {
    // Each step's own volume is finite even at the observer density floor.
    // Repetition in one hour overflows only the accumulated sum.
    let fixture_kg_s = f64::MAX / 60_000.0 / 1.005;

    for kind in ALL_WH_KINDS {
        let cfg = kind.config(fixture_kg_s, 0.0, 60.0, 60.0);
        let mut env = make_env(21.0);
        env.weather.mains_temp_c = 60.0;
        let mut wh = kind.build(&cfg, &env);
        if kind != WhKind::Tankless {
            wh.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .expect("ModeOverride Off");
        }
        let mut ports = fresh_ports(kind, wh.as_ref());
        let mut rejection = None;
        for _ in 0..2_000 {
            let before = wh.save_state().expect("pre-step checkpoint");
            prime_ports(kind, &mut ports, None);
            match wh.step(&env, Duration::from_secs(60), &mut ports) {
                Ok(()) => continue,
                Err(err) => {
                    rejection = Some((err, before));
                    break;
                }
            }
        }
        let (err, before) = rejection.expect("the accumulated draw volume must fail closed");
        assert!(
            err.to_string()
                .to_lowercase()
                .contains("accumulated dhw draw volume"),
            "{}: the error names the overflowing draw state: {err}",
            kind.label()
        );
        assert_eq!(
            wh.save_state().expect("post-error checkpoint"),
            before,
            "{}: tracker rejection must happen before control or tank mutation",
            kind.label()
        );
        assert_ports_have_no_contributions(kind, &ports);
    }
}

#[test]
fn water_heater_continuity_transfers_mean_verbatim_and_warns_above_high_limit() {
    let env = make_env(21.0);
    let mut donor_typed = WhKind::Resistance
        .config(0.0, 0.0, 70.0, 45.0)
        .typed::<ElectricResistanceWaterHeaterConfig>()
        .expect("resistance typed config");
    donor_typed.tank_nodes = Some(3);
    donor_typed.initial_tank_temp_c = Some(70.0);
    donor_typed.setpoint_c = Some(45.0);
    donor_typed.max_tank_temp_c = Some(300.0);
    let donor_cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        donor_typed,
    )
    .expect("donor config");
    let donor = WhKind::Resistance.build(&donor_cfg, &env);
    let state = donor
        .capture_continuity_state()
        .expect("a storage water heater captures continuity state");
    let EquipmentContinuityState::WaterHeater(water_heater) = &state else {
        panic!("a storage water heater captures the water-heater continuity domain");
    };
    assert_eq!(water_heater.mean_tank_temp_c, 70.0);
    assert_eq!(water_heater.draw_source_state, None);
    assert_eq!(water_heater.mains_source_state, None);
    assert_eq!(
        water_heater.appliance_draw_source_state,
        Some(hares_types::ScheduleSourceState::Stateless)
    );

    let mut replacement_typed = WhKind::HeatPump
        .config(0.0, 0.0, 20.0, 50.0)
        .typed::<HeatPumpWaterHeaterConfig>()
        .expect("hpwh typed config");
    replacement_typed.tank_nodes = Some(2);
    replacement_typed.initial_tank_temp_c = Some(20.0);
    replacement_typed.setpoint_c = Some(50.0);
    replacement_typed.max_tank_temp_c = Some(60.0);
    let replacement_cfg = EquipmentConfig::from_typed(
        "HPWH".to_string(),
        "Heat Pump Water Heater".to_string(),
        replacement_typed,
    )
    .expect("replacement config");
    let mut replacement = WhKind::HeatPump.build(&replacement_cfg, &env);
    replacement
        .apply_continuity_state(&state)
        .expect("valid continuity state applies");

    for node in 0..2 {
        assert_eq!(
            replacement
                .telemetry()
                .get(&tk::tank_node_key(node))
                .expect("replacement node temperature")
                .to_bits(),
            70.0_f64.to_bits(),
            "replacement node {node} initializes verbatim to the donor mean"
        );
    }
    assert_eq!(
        replacement
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("replacement tank average temperature")
            .to_bits(),
        70.0_f64.to_bits()
    );
    let mut warnings = Vec::new();
    replacement.drain_warnings(&mut warnings);
    assert!(
        warnings.iter().any(|warning| {
            let text = warning.to_string();
            text.contains("HPWH") && text.contains("high limit")
        }),
        "an over-limit replacement emits a structured warning: {warnings:?}"
    );

    let mut ports = fresh_ports(WhKind::HeatPump, replacement.as_ref());
    step_wh_kind(
        WhKind::HeatPump,
        replacement.as_mut(),
        &env,
        &mut ports,
        60,
        None,
    );
    assert_eq!(
        WhKind::HeatPump.heating_component_w(replacement.as_ref()),
        0.0,
        "the replacement high-limit cutout holds heating off"
    );
    let tank_after = replacement
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("replacement tank average temperature");
    assert!(
        tank_after > 60.0,
        "stored thermal energy stays unclamped above the 60 C limit; got {tank_after}"
    );
}

#[test]
fn storage_water_heater_continuity_covers_every_storage_class() {
    let storage = [
        WhKind::Resistance,
        WhKind::Gas,
        WhKind::HeatPump,
        WhKind::Indirect,
    ];
    let env = make_env(21.0);

    for (index, donor_kind) in storage.into_iter().enumerate() {
        let replacement_kind = storage[(index + 1) % storage.len()];
        let donor = donor_kind.build(&donor_kind.config(0.0, 0.0, 70.0, 45.0), &env);
        let state = donor
            .capture_continuity_state()
            .unwrap_or_else(|| panic!("{} captures continuity", donor_kind.label()));
        let mut replacement =
            replacement_kind.build(&replacement_kind.config(0.0, 0.0, 20.0, 50.0), &env);

        replacement
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| {
                panic!(
                    "{} -> {} continuity applies: {err}",
                    donor_kind.label(),
                    replacement_kind.label()
                )
            });

        assert_eq!(
            replacement
                .telemetry()
                .get(tk::TANK_AVG_TEMP_C)
                .expect("replacement tank average")
                .to_bits(),
            70.0_f64.to_bits(),
            "{} -> {} preserves the donor mean",
            donor_kind.label(),
            replacement_kind.label()
        );
        assert_eq!(
            replacement
                .telemetry()
                .get(&tk::tank_node_key(0))
                .expect("replacement node temperature")
                .to_bits(),
            70.0_f64.to_bits()
        );
    }
}

#[test]
fn water_heater_continuity_accepts_the_temperature_range_boundaries() {
    let env = make_env(21.0);
    let just_below_100_c = f64::from_bits(100.0_f64.to_bits() - 1);

    for accepted in [0.0, just_below_100_c] {
        let cfg = WhKind::Resistance.config(0.0, 0.0, 40.0, 50.0);
        let mut wh = WhKind::Resistance.build(&cfg, &env);
        let state = EquipmentContinuityState::WaterHeater(WaterHeaterContinuityState {
            mean_tank_temp_c: accepted,
            draw_source_state: None,
            mains_source_state: None,
            appliance_draw_source_state: Some(hares_types::ScheduleSourceState::Stateless),
        });

        wh.apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("continuity at {accepted} C applies: {err}"));

        assert_eq!(
            wh.telemetry()
                .get(&tk::tank_node_key(0))
                .expect("replacement node temperature")
                .to_bits(),
            accepted.to_bits()
        );
    }
}

#[test]
fn water_heater_continuity_rejects_incompatible_schedules_atomically() {
    let env = make_env(21.0);
    let donor = WhKind::Resistance.build(&WhKind::Resistance.config(0.0, 0.0, 70.0, 45.0), &env);
    let state = donor
        .capture_continuity_state()
        .expect("donor captures continuity");
    let replacement_typed = WhKind::Resistance
        .config(0.0, 0.0, 20.0, 50.0)
        .typed::<ElectricResistanceWaterHeaterConfig>()
        .expect("resistance typed config");
    let replacement_cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            appliance_draw_flow_rate_source: None,
            ..replacement_typed
        },
    )
    .expect("replacement config");
    let mut replacement = WhKind::Resistance.build(&replacement_cfg, &env);
    let before = replacement.save_state().expect("pre-attempt checkpoint");

    let err = replacement
        .apply_continuity_state(&state)
        .expect_err("a missing appliance schedule rejects the donor's schedule state");

    assert!(
        err.to_string()
            .contains("schedule state cannot be restored"),
        "the rejection names schedule compatibility: {err}"
    );
    assert_eq!(
        replacement.save_state().expect("post-rejection checkpoint"),
        before,
        "a schedule mismatch leaves the replacement unchanged"
    );
}

#[test]
fn tank_continuity_mean_uses_unequal_node_volumes() {
    let mut tank = StratifiedTank::new(StratifiedTankConfig {
        n_nodes: 2,
        height_m: 1.2,
        diameter_m: 0.5,
        ua_w_per_k: 0.0,
        conductivity_w_m_k: 0.0,
        initial_temp_c: 20.0,
        element_nodes: [Some(0), None],
        node_volumes_m3: None,
        ua_end_cap_w_per_k: None,
    })
    .expect("two-node tank");
    tank.step(20.0, 0.0, 20.0, &[(0, 6_000.0)], Duration::from_secs(60))
        .expect("top-node heating stratifies the tank");
    let temps = tank.node_temps();
    let volumes = tank.node_volumes_m3();
    assert!(temps[0] > temps[1], "the top node is hotter");
    let expected = temps[0] + (temps[1] - temps[0]) * volumes[1] / (volumes[0] + volumes[1]);
    let arithmetic_mean = (temps[0] + temps[1]) / 2.0;

    let mean = tank.volume_weighted_mean_temp_c();

    assert!(
        (mean - expected).abs() <= 1e-12,
        "the continuity mean is volume weighted: {mean} vs {expected}"
    );
    assert!(
        (mean - arithmetic_mean).abs() > 0.1,
        "the unequal two-node volumes distinguish the weighted and arithmetic means"
    );
    tank.set_uniform_temperature_c(mean)
        .expect("valid mean applies uniformly");
    assert!(
        tank.node_temps()
            .iter()
            .all(|temperature| temperature.to_bits() == mean.to_bits()),
        "every replacement node receives the mean verbatim"
    );
}

#[test]
fn water_heater_continuity_preserves_every_schedule_cursor() {
    let mut env = make_env(21.0);
    let donor_typed = WhKind::Resistance
        .config(0.0, 0.0, 70.0, 45.0)
        .typed::<ElectricResistanceWaterHeaterConfig>()
        .expect("resistance typed config");
    let donor_typed = ElectricResistanceWaterHeaterConfig {
        draw_flow_rate_source: Some(noisy_schedule_source(0.02, 1)),
        mains_temp_c_source: Some(noisy_schedule_source(15.0, 2)),
        appliance_draw_flow_rate_source: Some(noisy_schedule_source(0.01, 3)),
        ..donor_typed
    };
    let donor_cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        donor_typed.clone(),
    )
    .expect("donor config");
    let mut donor = WhKind::Resistance.build(&donor_cfg, &env);
    env.weather.mains_temp_c = f64::NAN;
    let mut donor_ports = fresh_ports(WhKind::Resistance, donor.as_ref());
    step_wh_kind(
        WhKind::Resistance,
        donor.as_mut(),
        &env,
        &mut donor_ports,
        60,
        None,
    );
    let state = donor
        .capture_continuity_state()
        .expect("donor captures all schedule positions");

    let replacement_cfg = EquipmentConfig::from_typed(
        "RWH".to_string(),
        "Resistance Water Heater".to_string(),
        ElectricResistanceWaterHeaterConfig {
            initial_tank_temp_c: Some(20.0),
            ..donor_typed
        },
    )
    .expect("replacement config");
    let mut replacement = WhKind::Resistance.build(&replacement_cfg, &make_env(21.0));
    replacement
        .apply_continuity_state(&state)
        .expect("continuity applies every schedule position");
    assert_eq!(
        replacement.capture_continuity_state(),
        Some(state),
        "capture after apply reproduces every donor cursor and RNG position"
    );

    let mut donor_ports = fresh_ports(WhKind::Resistance, donor.as_ref());
    let mut replacement_ports = fresh_ports(WhKind::Resistance, replacement.as_ref());
    step_wh_kind(
        WhKind::Resistance,
        donor.as_mut(),
        &env,
        &mut donor_ports,
        60,
        None,
    );
    step_wh_kind(
        WhKind::Resistance,
        replacement.as_mut(),
        &env,
        &mut replacement_ports,
        60,
        None,
    );

    assert_eq!(
        replacement.save_state().expect("replacement checkpoint"),
        donor.save_state().expect("continuous donor checkpoint"),
        "the next step matches the uninterrupted donor, including all schedule states"
    );
    assert_eq!(
        replacement
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("replacement draw")
            .to_bits(),
        donor
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("continuous donor draw")
            .to_bits()
    );
}

#[test]
fn water_heater_continuity_rejects_invalid_temperatures_atomically() {
    let env = make_env(21.0);
    let cfg = WhKind::Resistance.config(0.0, 0.0, 40.0, 50.0);
    let mut wh = WhKind::Resistance.build(&cfg, &env);
    let mut initial_warnings = Vec::new();
    wh.drain_warnings(&mut initial_warnings);
    let before = wh.save_state().expect("pre-attempt checkpoint");

    for bad_temp in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -1.0,
        100.0,
        100.5,
    ] {
        let state = EquipmentContinuityState::WaterHeater(WaterHeaterContinuityState {
            mean_tank_temp_c: bad_temp,
            draw_source_state: None,
            mains_source_state: None,
            appliance_draw_source_state: None,
        });
        let err = wh
            .apply_continuity_state(&state)
            .expect_err("out-of-range or non-finite continuity temperature is rejected");
        assert!(
            err.to_string().contains("mean tank temperature"),
            "rejection names the invalid continuity temperature: {err}"
        );
        assert_eq!(
            wh.save_state().expect("post-rejection checkpoint"),
            before,
            "rejected continuity at {bad_temp} leaves the replacement unchanged"
        );
        let mut warnings = Vec::new();
        wh.drain_warnings(&mut warnings);
        assert!(
            warnings.is_empty(),
            "rejected continuity emits no replacement warning: {warnings:?}"
        );
    }
}

#[test]
fn reused_water_heater_candidate_resets_prior_controls_and_output_on_preserve() {
    let env = make_env(21.0);
    let cold_state = EquipmentContinuityState::WaterHeater(WaterHeaterContinuityState {
        mean_tank_temp_c: 20.0,
        draw_source_state: None,
        mains_source_state: None,
        appliance_draw_source_state: Some(hares_types::ScheduleSourceState::Stateless),
    });

    for kind in [
        WhKind::Gas,
        WhKind::Resistance,
        WhKind::Indirect,
        WhKind::HeatPump,
    ] {
        // Configured 50 C setpoint, 0.02 kg/s draw so UsageMultiplier changes are observable.
        let cfg = kind.config(0.02, 0.0, 20.0, 50.0);

        // Fresh candidate receiving the preserved cold tank.
        let mut fresh = kind.build(&cfg, &env);
        fresh
            .apply_continuity_state(&cold_state)
            .unwrap_or_else(|err| panic!("{}: fresh preserve failed: {err}", kind.label()));
        let fresh_post_preserve_core = fresh.core_output().clone();
        fresh.update_control(&env);
        let mut fresh_out_ports = fresh_ports(kind, fresh.as_ref());
        step_wh_kind(
            kind,
            fresh.as_mut(),
            &env,
            &mut fresh_out_ports,
            60,
            Some(75.0),
        );
        assert!(
            fresh
                .core_output()
                .state
                .operating_mode
                .is_some_and(|mode| mode.is_active()),
            "{}: precondition: fresh candidate must heat the preserved cold tank, got {:?}",
            kind.label(),
            fresh.core_output().state.operating_mode
        );

        // Reused candidate: first run an active heating step so operational
        // telemetry and core_output are non-zero, then latch prior-life
        // controls (mode override, duty cycle, DR, load fraction, usage
        // multiplier, and lowered runtime setpoint) before Preserve.
        let mut reused = kind.build(&cfg, &env);
        let gas_provenance = (kind == WhKind::Gas).then(|| {
            (
                reused
                    .telemetry()
                    .get(tk::BURNER_EFFICIENCY)
                    .expect("gas burner efficiency"),
                reused
                    .telemetry()
                    .get(tk::BURNER_EFFICIENCY_SOURCE)
                    .expect("gas burner efficiency source"),
            )
        });
        reused.update_control(&env);
        let mut prior_ports = fresh_ports(kind, reused.as_ref());
        step_wh_kind(
            kind,
            reused.as_mut(),
            &env,
            &mut prior_ports,
            60,
            Some(75.0),
        );
        assert!(
            reused.core_output() != &hares_types::CoreOutput::default(),
            "{}: precondition: prior active step populates core_output",
            kind.label()
        );
        assert!(
            reused
                .telemetry()
                .get(tk::SKIN_LOSS_W)
                .is_some_and(|loss_w| loss_w != 0.0),
            "{}: precondition: prior active step populates tank skin-loss telemetry",
            kind.label()
        );
        for signal in [
            ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            ControlSignal::DutyCycle {
                on_fraction: 0.2,
                period_s: Some(600.0),
                component: None,
            },
            ControlSignal::DemandResponse {
                level: hares_types::DRLevel::GridEmergency,
                duration_s: Some(600.0),
            },
            ControlSignal::LoadFraction { fraction: 0.2 },
            ControlSignal::UsageMultiplier { multiplier: 2.5 },
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(15.0),
                cooling_setpoint_c: None,
                deadband_c: Some(8.0),
            },
        ] {
            reused.apply_control(&signal).unwrap_or_else(|err| {
                panic!("{}: prior control {signal:?} failed: {err}", kind.label())
            });
        }
        if kind == WhKind::HeatPump {
            for component in [
                DutyCycleComponent::Compressor,
                DutyCycleComponent::BackupElement,
            ] {
                reused
                    .apply_control(&ControlSignal::DutyCycle {
                        on_fraction: 0.2,
                        period_s: Some(600.0),
                        component: Some(component),
                    })
                    .unwrap_or_else(|err| {
                        panic!(
                            "{}: prior component duty cycle {component:?} failed: {err}",
                            kind.label()
                        )
                    });
            }
        }

        reused
            .apply_continuity_state(&cold_state)
            .unwrap_or_else(|err| panic!("{}: reused preserve failed: {err}", kind.label()));

        // Immediate snapshot after Preserve must clear stale operational
        // output and telemetry while keeping static provenance and the
        // transferred tank temperature.
        assert_eq!(
            reused.core_output(),
            &fresh_post_preserve_core,
            "{}: reused candidate core_output must match fresh baseline on preserve",
            kind.label()
        );
        assert_eq!(
            reused.telemetry().get(tk::TANK_AVG_TEMP_C),
            Some(20.0),
            "{}: preserved tank temperature must publish immediately",
            kind.label()
        );
        assert_eq!(
            reused.telemetry().get(tk::DRAW_FLOW_RATE_KG_S),
            Some(0.0),
            "{}: stale draw flow telemetry must clear on preserve",
            kind.label()
        );
        assert_eq!(
            reused.telemetry().get(tk::SKIN_LOSS_W),
            Some(0.0),
            "{}: stale tank skin-loss telemetry must clear on preserve",
            kind.label()
        );
        if let Some((eff, src)) = gas_provenance {
            assert_eq!(
                reused.telemetry().get(tk::BURNER_EFFICIENCY),
                Some(eff),
                "GasWH static BURNER_EFFICIENCY must survive preserve reset"
            );
            assert_eq!(
                reused.telemetry().get(tk::BURNER_EFFICIENCY_SOURCE),
                Some(src),
                "GasWH static BURNER_EFFICIENCY_SOURCE must survive preserve reset"
            );
        }

        // Next step must heat the preserved cold tank identically to a fresh
        // candidate (not stay off or throttled under prior-life controls).
        reused.update_control(&env);
        let mut reused_ports = fresh_ports(kind, reused.as_ref());
        step_wh_kind(
            kind,
            reused.as_mut(),
            &env,
            &mut reused_ports,
            60,
            Some(75.0),
        );
        assert_ports_bitwise_equal(kind, &fresh_out_ports, &reused_ports);
        assert_eq!(
            reused.save_state().expect("reused state"),
            fresh.save_state().expect("fresh state"),
            "{}: reused candidate must match fresh candidate after preserve and step",
            kind.label()
        );
    }
}
