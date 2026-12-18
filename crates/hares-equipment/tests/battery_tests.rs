use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_equipment::{BatteryConfig, ConfigPayload, Equipment, EquipmentConfig, battery::Battery};
use hares_types::{
    BmsMode, BusId, ControlSignal, EnvironmentState, GridExportRule, GridState, HaresError,
    IslandTransfer, PortContribution, PortSlots, WeatherState, ZoneId, ZoneState,
};

// ---------------------------------------------------------------------------
// Test fixtures
// ---------------------------------------------------------------------------

fn base_env() -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: 21.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 25.0,
            outdoor_humidity_ratio: 0.005,
            outdoor_wet_bulb_c: 15.0,
            outdoor_enthalpy_j_kg: 22_800.0,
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
            .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
            .single()
            .expect("valid"),
        time_res: chrono::Duration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn base_battery_config() -> BatteryConfig {
    BatteryConfig {
        backed_buses: None,
        equipment_id: None,
        zone_id: None,
        capacity_j: 13.5 * 3.6e6,
        max_charge_w: 5000.0,
        max_discharge_w: 5000.0,
        n_series: None,
        n_parallel: None,
        ah_cell: None,
        v_cell: None,
        cell_resistance_ohm: None,
        pack_voltage_v: None,
        chemistry: None,
        standby_power_w: Some(0.0),
        self_discharge_pct_per_day: None,
        min_soc: Some(0.15),
        max_soc: Some(0.95),
        initial_soc: Some(0.5),
        initial_cell_temp_c: None,
        import_limit_w: None,
        export_limit_w: None,
        dc_pv: None,
        inverter_ac_limit_w: None,
        dc_dc_efficiency: None,
        heater_power_w: None,
        heater_threshold_c: None,
        min_discharge_temp_c: None,
        full_power_temp_c: None,
        min_charge_temp_c: None,
        cell_thermal_mass_j_per_k: None,
        cell_ua_w_per_k: None,
        inverter_efficiency: Some(0.97),
        charge_efficiency: Some(0.97),
        discharge_efficiency: Some(0.97),
        bms_mode: None,
        grid_export_rule: None,
        power_factor: None,
        inverter_capacity_va: None,
        grid_forming: None,
        min_dwell_steps: 0,
        der_1547: None,
        bypass_mode: false,
        pass_through_limit_w: None,
        bypass_efficiency: None,
        bypass_charge_limit_w: None,
        island_transfer: IslandTransfer::StepLag,
    }
}

fn battery_config() -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        base_battery_config(),
    )
    .unwrap()
}

/// Initialize a battery with default test config and return it ready to step.
fn make_battery() -> Battery {
    let config = battery_config();
    let env = base_env();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    bat
}

/// Run N identical steps against the battery, discarding port state between steps.
fn step_n(bat: &mut Battery, n: u32, env: &EnvironmentState) {
    let dt = Duration::from_secs(60);
    for _ in 0..n {
        let mut ports = PortSlots::default();
        bat.step(env, dt, &mut ports).expect("step");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn charge_increases_soc() {
    let mut bat = make_battery();
    let env = base_env();
    let soc_before = bat.telemetry().get("soc").expect("soc telemetry");

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply charge setpoint");

    step_n(&mut bat, 60, &env);

    let soc_after = bat.telemetry().get("soc").expect("soc telemetry");
    assert!(
        soc_after > soc_before,
        "SOC should increase after charging: before={soc_before:.4} after={soc_after:.4}"
    );

    // Verify ΔSOC magnitude: 60 steps × 60s × 3kW × η=0.97 / 13.5kWh ≈ 0.216
    let delta_soc = soc_after - soc_before;
    let expected_delta = 3.0 * (60.0 * 60.0 / 3600.0) * 0.97 / 13.5;
    assert!(
        (delta_soc - expected_delta).abs() < expected_delta * 0.10,
        "SOC gain {delta_soc:.4} must be within 10% of expected {expected_delta:.4} \
         (3kW × 1h × η=0.97 / 13.5kWh); ohmic losses account for the remainder"
    );
}

#[test]
fn discharge_decreases_soc() {
    let mut bat = make_battery();
    let env = base_env();
    let soc_before = bat.telemetry().get("soc").expect("soc telemetry");

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply discharge setpoint");

    step_n(&mut bat, 60, &env);

    let soc_after = bat.telemetry().get("soc").expect("soc telemetry");
    assert!(
        soc_after < soc_before,
        "SOC should decrease after discharging: before={soc_before:.4} after={soc_after:.4}"
    );

    // Verify ΔSOC magnitude: 60 steps × 60s × 3kW / (η=0.97) / 13.5kWh ≈ 0.229
    let delta_soc = soc_before - soc_after;
    let expected_delta = 3.0 * (60.0 * 60.0 / 3600.0) / 0.97 / 13.5;
    assert!(
        (delta_soc - expected_delta).abs() < expected_delta * 0.10,
        "SOC loss {delta_soc:.4} must be within 10% of expected {expected_delta:.4} \
         (3kW × 1h / η=0.97 / 13.5kWh); ohmic losses account for the remainder"
    );
}

#[test]
fn soc_clamped_at_min_max() {
    let env = base_env();
    let dt = Duration::from_secs(60);

    // Discharge from a low initial SOC -- SOC must not fall below min_soc.
    {
        let config = EquipmentConfig::from_typed(
            "Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                initial_soc: Some(0.16),
                grid_forming: None,
                min_dwell_steps: 0,
                ..base_battery_config()
            },
        )
        .unwrap();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("apply discharge setpoint");

        // Run many steps so the SOC would fall far below min if not clamped.
        for _ in 0..120 {
            let mut ports = PortSlots::default();
            bat.step(&env, dt, &mut ports).expect("step");
        }

        let soc = bat.telemetry().get("soc").expect("soc");
        assert!(
            soc >= 0.15 - 1e-4,
            "SOC must not drop below min_soc=0.15: got {soc:.6}"
        );
    }

    // Charge from a high initial SOC -- SOC must not exceed max_soc.
    {
        let config = EquipmentConfig::from_typed(
            "Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                initial_soc: Some(0.94),
                grid_forming: None,
                min_dwell_steps: 0,
                ..base_battery_config()
            },
        )
        .unwrap();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("apply charge setpoint");

        for _ in 0..120 {
            let mut ports = PortSlots::default();
            bat.step(&env, dt, &mut ports).expect("step");
        }

        let soc = bat.telemetry().get("soc").expect("soc");
        assert!(
            soc <= 0.95 + 1e-4,
            "SOC must not exceed max_soc=0.95: got {soc:.6}"
        );
    }
}

#[test]
fn round_trip_efficiency_below_unity() {
    // Charge for N steps, then discharge for the same N steps.
    // Energy delivered to the grid on discharge must be less than energy drawn during charging.
    let mut bat = make_battery();
    let env = base_env();
    let dt = Duration::from_secs(60);
    let n_steps = 30_u32;
    let charge_w = 3000.0_f64;

    let soc_start = bat.telemetry().get("soc").expect("soc at start");

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: charge_w,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");

    let mut energy_in_kwh = 0.0_f64;
    for _ in 0..n_steps {
        let mut ports = PortSlots::default();
        bat.step(&env, dt, &mut ports).expect("step");
        let p_net = ports.electrical.net_active_w();
        // Only tally positive (charging) contribution.
        if p_net > 0.0 {
            energy_in_kwh += p_net * (60.0 / 3600.0) / 1_000.0;
        }
    }

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -charge_w,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("discharge setpoint");

    let mut energy_out_kwh = 0.0_f64;
    for _ in 0..n_steps {
        let mut ports = PortSlots::default();
        bat.step(&env, dt, &mut ports).expect("step");
        let p_net = ports.electrical.net_active_w();
        // Only tally negative (discharging) contribution.
        if p_net < 0.0 {
            energy_out_kwh += p_net.abs() * (60.0 / 3600.0) / 1_000.0;
        }
    }

    assert!(
        energy_in_kwh > 0.0,
        "No energy was recorded during charging phase"
    );
    assert!(
        energy_out_kwh > 0.0,
        "No energy was recorded during discharging phase"
    );
    // With non-unity charge/discharge efficiency, requesting symmetric AC
    // charge/discharge power for equal durations must reduce SOC.
    let soc_end = bat.telemetry().get("soc").expect("soc at end");
    assert!(
        soc_end < soc_start,
        "Round-trip losses must reduce SOC for symmetric AC setpoints: \
         start={soc_start:.6}, end={soc_end:.6}, energy_in={energy_in_kwh:.4} kWh, energy_out={energy_out_kwh:.4} kWh"
    );
}

#[test]
fn self_consumption_charges_when_exporting() {
    // Pre-populate ports with -5 kW (PV generation surplus), then battery step
    // should charge to absorb the export.
    let mut bat = make_battery();
    let env = base_env();

    // Enable self-consumption (default after init, but be explicit).
    bat.apply_control(&ControlSignal::SelfConsumption {
        enabled: true,
        solar_only_charging: false,
    })
    .expect("enable self-consumption");

    let dt = Duration::from_secs(60);
    let mut ports = PortSlots::default();
    // Simulate -5 kW generation from a prior Independent-stage PV unit.
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: -5_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("accumulate PV generation");

    bat.step(&env, dt, &mut ports).expect("step");

    // The battery should have charged -- active_power_w at the port is positive (load).
    // The port net after both PV and battery contributions will still be negative, but
    // battery's own telemetry shows it absorbed power.
    let active_kw = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active_power_kw");
    assert!(
        active_kw > 0.0,
        "Battery should charge (positive active_power_w) when there is PV export: got {active_kw:.4}"
    );
}

#[test]
fn self_consumption_discharges_when_importing() {
    // Pre-populate ports with +3 kW load, battery step should discharge.
    let mut bat = make_battery();
    let env = base_env();

    bat.apply_control(&ControlSignal::SelfConsumption {
        enabled: true,
        solar_only_charging: false,
    })
    .expect("enable self-consumption");

    let dt = Duration::from_secs(60);
    let mut ports = PortSlots::default();
    // Simulate +3 kW net load from other equipment.
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 3_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("accumulate load");

    bat.step(&env, dt, &mut ports).expect("step");

    // Battery discharges -- active_power_w in telemetry is negative (generation).
    let active_kw = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active_power_kw");
    assert!(
        active_kw < 0.0,
        "Battery should discharge (negative active_power_w) when there is net load: got {active_kw:.4}"
    );
}

#[test]
fn inverter_efficiency_applied() {
    // Charge at a known AC setpoint and verify that SOC gain reflects inverter losses.
    // When inverter_efficiency=0.97 is given, the charge direction uses sqrt(0.97) ≈ 0.9849,
    // so DC stored = AC * sqrt(eta), and the round-trip loss is eta = sqrt(eta)^2 = 0.97.
    let mut bat = make_battery();
    let env = base_env();
    let dt = Duration::from_secs(3600); // One hour step for easy energy arithmetic.
    let charge_w = 2000.0_f64;
    let inverter_eta = 0.97_f64;
    let charge_eta = inverter_eta.sqrt(); // per-direction efficiency from symmetric split

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: charge_w,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");

    let soc_before = bat.telemetry().get("soc").expect("soc");
    let mut ports = PortSlots::default();
    bat.step(&env, dt, &mut ports).expect("step");
    let soc_after = bat.telemetry().get("soc").expect("soc");

    // AC energy drawn from grid.
    let ac_energy_kwh = charge_w / 1000.0; // 2 kW × 1 h
    // DC energy into cells ≈ AC × charge_eta (ignoring ohmic losses for this assertion).
    let dc_energy_expected_kwh = ac_energy_kwh * charge_eta;
    let soc_gain = soc_after - soc_before;
    // Energy stored = soc_gain × capacity_j. Ohmic losses reduce it slightly, so actual <= dc_expected.
    let energy_stored_kwh = soc_gain * 13.5;
    assert!(
        energy_stored_kwh <= dc_energy_expected_kwh + 1e-4,
        "Energy stored ({energy_stored_kwh:.4} kWh) must not exceed AC×sqrt(eta) \
         ({dc_energy_expected_kwh:.4} kWh)"
    );
    // At 0.148C (2kW/13.5kWh), ohmic losses are <2%. Tighten lower bound
    // to catch incorrect pack resistance computation.
    assert!(
        energy_stored_kwh > dc_energy_expected_kwh * 0.97,
        "Energy stored ({energy_stored_kwh:.4} kWh) should be within 3% of DC expected \
         ({dc_energy_expected_kwh:.4} kWh); ohmic losses at 0.148C are <2%"
    );
    // Verify that losses are present (not a perfect-efficiency no-op).
    assert!(
        energy_stored_kwh < ac_energy_kwh,
        "Energy stored ({energy_stored_kwh:.4} kWh) must be less than AC energy drawn \
         ({ac_energy_kwh:.4} kWh) due to inverter conversion losses"
    );
}

#[test]
fn power_limits_respected() {
    // Apply a setpoint far above max_charge_w=5.0 kW and verify actual port power
    // is clamped to that hardware limit.
    let mut bat = make_battery();
    let env = base_env();
    let dt = Duration::from_secs(60);

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 100000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply oversized setpoint");

    let mut ports = PortSlots::default();
    bat.step(&env, dt, &mut ports).expect("step");

    let active_w = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active_power_kw");
    assert!(
        active_w <= 5000.0 + 1e-6,
        "Active power must be clamped to the max_charge_w=5.0 kW hardware limit: got {active_w:.4}"
    );
    assert!(
        active_w > 0.0,
        "Battery should be charging: got {active_w:.4}"
    );
}

#[test]
fn idle_no_power_flow() {
    // No control signal applied (self_consumption is re-enabled after init
    // but with no net load in ports, there is nothing to respond to).
    // active_power_w should be approximately zero (only standby_power_w=0 in test config).
    let mut bat = make_battery();
    let env = base_env();

    // Explicitly disable self-consumption so there is no background logic.
    // This isolates the no-signal idle path.
    bat.apply_control(&ControlSignal::SelfConsumption {
        enabled: false,
        solar_only_charging: false,
    })
    .expect("disable self-consumption");

    // Also clear power setpoint (disabled by SelfConsumption apply).
    // No PowerSetpoint → no SOC target → no self-consumption → idle.
    let dt = Duration::from_secs(60);
    let mut ports = PortSlots::default();
    bat.step(&env, dt, &mut ports).expect("step");

    let active_kw = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active_power_kw");
    // standby_power_w was set to 0.0 in test config.
    assert!(
        active_kw.abs() < 1e-6,
        "Idle battery with no control and no load should have ~0 kW flow: got {active_kw:.6}"
    );
}

#[test]
fn checkpoint_preserves_soc_and_mode() {
    let mut bat = make_battery();
    let env = base_env();
    let dt = Duration::from_secs(60);

    // Charge for a while to move SOC away from initial 0.5.
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 4.0000,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");

    step_n(&mut bat, 30, &env);

    let soc_before_save = bat.telemetry().get("soc").expect("soc");

    // Save state.
    let checkpoint = bat.save_state().unwrap();

    // Continue stepping to mutate state further.
    step_n(&mut bat, 30, &env);
    let soc_after_mutation = bat.telemetry().get("soc").expect("soc");
    assert!(
        soc_after_mutation > soc_before_save,
        "SOC should have increased after further charging"
    );

    // Restore checkpoint.
    bat.load_state(&checkpoint).expect("load_state");
    let soc_after_restore = bat.telemetry().get("soc").expect("soc");

    assert!(
        (soc_after_restore - soc_before_save).abs() < 1e-9,
        "SOC after load_state must match pre-save SOC: expected {soc_before_save:.6}, got {soc_after_restore:.6}"
    );

    // Battery should still function correctly after restore.
    let mut ports = PortSlots::default();
    bat.step(&env, dt, &mut ports).expect("step after restore");
    let soc_stepped = bat.telemetry().get("soc").expect("soc");
    assert!(
        soc_stepped > soc_before_save,
        "Battery should continue charging after restore (soc={soc_stepped:.6} > pre-save={soc_before_save:.6})"
    );
}

// ---------------------------------------------------------------------------
// bms_mode / grid_export_rule parsing
// ---------------------------------------------------------------------------

use serde_json::{Value, json};

/// The battery config as a typed JSON payload with the control fields
/// patched to the given values: the JSON shape every config source (the
/// override merge, the Python surface) ultimately deserializes from.
fn config_json_with_controls(bms_mode: Value, grid_export_rule: Value) -> Value {
    let mut base = serde_json::to_value(base_battery_config()).expect("the base config serializes");
    let object = base.as_object_mut().expect("the config is a JSON object");
    object.insert("bms_mode".to_string(), bms_mode);
    object.insert("grid_export_rule".to_string(), grid_export_rule);
    base
}

fn config_from_payload(payload: Value) -> EquipmentConfig {
    EquipmentConfig::with_payload(
        "Battery".to_string(),
        "Battery".to_string(),
        ConfigPayload::Typed {
            type_name: "Battery".to_string(),
            version: 1,
            data: payload,
        },
    )
}

/// A bare variant identifier, the legacy double-encoded JSON string, and
/// the typed mode object are all accepted spellings of the same control;
/// the typed object is canonicalized to its JSON text in the field.
#[test]
fn battery_config_accepts_bare_double_encoded_and_object_control_payloads() {
    let self_consumption = json!({"SelfConsumption": {
        "min_soc": 0.1,
        "max_soc": 1.0,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }});

    for (bms_mode, grid_export_rule) in [
        (json!("Manual"), json!("Unrestricted")),
        (json!("Manual"), json!("SolarOnly")),
        (json!("Manual"), json!("Disabled")),
        (json!("\"Manual\""), json!("\"Unrestricted\"")),
        (self_consumption.clone(), json!("\"Disabled\"")),
    ] {
        let cfg: BatteryConfig = serde_json::from_value(config_json_with_controls(
            bms_mode.clone(),
            grid_export_rule,
        ))
        .expect("the spelling is a declared control");
        cfg.validate()
            .expect("the spelling parses into a valid control");
    }

    let object_payload: BatteryConfig = serde_json::from_value(config_json_with_controls(
        self_consumption.clone(),
        json!("Unrestricted"),
    ))
    .expect("the typed object is a declared control");
    assert_eq!(
        object_payload.bms_mode.as_deref(),
        Some(self_consumption.to_string().as_str()),
        "a typed object payload is canonicalized to its JSON text"
    );
}

/// Numbers, booleans, arrays, and null-typed junk name no control policy:
/// the field deserializer rejects them fail-closed instead of letting a
/// mistyped value through to a default.
#[test]
fn battery_config_rejects_non_control_payload_types() {
    for bad in [json!(42), json!(true), json!(["Manual"]), json!(1.5)] {
        for field in ["bms_mode", "grid_export_rule"] {
            let (mode, rule) = match field {
                "bms_mode" => (bad.clone(), Value::Null),
                _ => (Value::Null, bad.clone()),
            };
            let err =
                serde_json::from_value::<BatteryConfig>(config_json_with_controls(mode, rule))
                    .expect_err("a number, boolean, or array names no control policy");
            assert!(
                err.to_string()
                    .contains("expected a JSON string, object, or null"),
                "the {field} rejection must name the expected shape, got: {err}"
            );
        }
    }
}

/// An unknown bare variant, a malformed payload string, and a
/// domain-invalid mode all fail `validate()` naming the offending field:
/// JSON shape alone must not admit an invalid control.
#[test]
fn battery_config_validate_rejects_invalid_control_payloads() {
    let rejects = |bms_mode: Value, grid_export_rule: Value| {
        let payload: BatteryConfig =
            serde_json::from_value(config_json_with_controls(bms_mode, grid_export_rule))
                .expect("the payload is type-valid");
        payload.validate()
    };

    let unknown_variant = rejects(json!("Nonsense"), Value::Null)
        .expect_err("an unknown bare variant must be rejected");
    assert!(
        unknown_variant.to_string().contains("bms_mode"),
        "the error must name bms_mode, got: {unknown_variant}"
    );

    let malformed = rejects(json!("{\"SelfConsumption\":"), Value::Null)
        .expect_err("a malformed payload string must be rejected");
    assert!(
        malformed.to_string().contains("bms_mode"),
        "the error must name bms_mode, got: {malformed}"
    );

    let inverted_window = json!({"SelfConsumption": {
        "min_soc": 0.9,
        "max_soc": 0.2,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }});
    let domain_invalid =
        rejects(inverted_window, Value::Null).expect_err("a domain-invalid mode must be rejected");
    assert!(
        domain_invalid.to_string().contains("bms_mode")
            && domain_invalid.to_string().contains("min_soc"),
        "the error must name bms_mode and carry the validator detail, got: {domain_invalid}"
    );

    let unknown_rule = rejects(Value::Null, json!("Nonsense"))
        .expect_err("an unknown grid_export_rule must be rejected");
    assert!(
        unknown_rule.to_string().contains("grid_export_rule"),
        "the error must name grid_export_rule, got: {unknown_rule}"
    );
}

/// Init reads the same control spellings the config validates: bare
/// identifiers and typed objects land as the parsed mode and rule, and
/// an invalid rule fails init naming the field.
#[test]
fn battery_init_applies_bare_and_object_control_payloads() {
    let env = base_env();
    let self_consumption = json!({"SelfConsumption": {
        "min_soc": 0.1,
        "max_soc": 1.0,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }});

    for (bms_mode, expected_mode, grid_export_rule, expected_rule) in [
        (
            json!("Manual"),
            &BmsMode::Manual,
            json!("Disabled"),
            &GridExportRule::Disabled,
        ),
        (
            json!("\"Manual\""),
            &BmsMode::Manual,
            json!("\"SolarOnly\""),
            &GridExportRule::SolarOnly,
        ),
        (
            self_consumption.clone(),
            &BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 1.0,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            json!("Unrestricted"),
            &GridExportRule::Unrestricted,
        ),
    ] {
        let config = config_from_payload(config_json_with_controls(
            bms_mode.clone(),
            grid_export_rule,
        ));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("the control must init");
        assert_eq!(bat.bms_mode(), expected_mode);
        assert_eq!(&bat.grid_export_rule(), expected_rule);
    }

    let invalid_rule =
        config_from_payload(config_json_with_controls(Value::Null, json!("Nonsense")));
    let mut bat = Battery::new(invalid_rule.clone());
    let err = bat
        .init(&invalid_rule, &env)
        .expect_err("an unknown grid_export_rule must fail init");
    assert!(
        err.to_string().contains("grid_export_rule"),
        "the error must name grid_export_rule, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// DC-coupled hybrid battery
// ---------------------------------------------------------------------------

use hares_equipment::{DcPvConfig, PvMountLocation};
use hares_types::SurfaceIrradiance;

fn dc_pv_config() -> DcPvConfig {
    DcPvConfig {
        capacity_w: 5000.0,
        tilt_deg: Some(30.0),
        azimuth_deg: Some(180.0),
        mount_location: PvMountLocation::Roof,
        attached_boundary_id: None,
        module_type: None,
        noct_c: None,
        array_type: None,
        system_losses_fraction: None,
        surface_resolution_deg: Some(5.0),
        sam_lut_path: None,
        soiling: None,
        shading: None,
        iam: None,
        bifacial: None,
        arrays: None,
    }
}

fn hybrid_config(dc_pv: DcPvConfig, grid_forming: Option<bool>) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5000.0),
            grid_forming,
            ..base_battery_config()
        },
    )
    .unwrap()
}

/// A daytime environment with the hybrid config's irradiance surfaces
/// registered. `outage` de-energizes the utility; `island_bus_pu` optionally
/// energizes the island bus.
fn hybrid_env(
    dc_pv: &DcPvConfig,
    direct_w_m2: f64,
    outage: bool,
    island_bus_pu: Option<f64>,
) -> EnvironmentState {
    let mut env = base_env();
    let orientations = dc_pv
        .as_harvest_spec()
        .irradiance_orientations("Battery")
        .expect("orientations");
    env.weather.solar_irradiance = orientations
        .iter()
        .map(|o| SurfaceIrradiance {
            surface_id: o.surface_id,
            direct_w_m2,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        })
        .collect();
    env.weather.dni_w_m2 = direct_w_m2;
    env.weather.solar_altitude_deg = 45.0;
    env.weather.solar_azimuth_deg = 180.0;
    if outage {
        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = island_bus_pu;
    }
    env
}

fn make_hybrid(dc_pv: DcPvConfig, grid_forming: Option<bool>, env: &EnvironmentState) -> Battery {
    let config = hybrid_config(dc_pv, grid_forming);
    let mut bat = Battery::new(config.clone());
    bat.init(&config, env).expect("hybrid init");
    bat
}

fn make_hybrid_with_config(config: BatteryConfig, env: &EnvironmentState) -> Battery {
    let equipment =
        EquipmentConfig::from_typed("Battery".to_string(), "Battery".to_string(), config)
            .expect("hybrid config");
    let mut bat = Battery::new(equipment.clone());
    bat.init(&equipment, env).expect("hybrid init");
    bat
}

#[test]
fn hybrid_charges_from_dc_solar_and_reports_the_dc_bus() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    let soc_before = bat.telemetry().get("soc").expect("soc");

    let mut ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid step");

    let soc_after = bat.telemetry().get("soc").expect("soc");
    assert!(
        soc_after > soc_before,
        "DC solar must charge the pack: {soc_before:.4} -> {soc_after:.4}"
    );
    let dc_kw = bat.telemetry().get("dc_power_kw").expect("dc_power_kw");
    assert!(dc_kw > 0.0, "the DC harvest is published: {dc_kw}");
    let pv_to_batt = bat
        .telemetry()
        .get("pv_to_battery_dc_kw")
        .expect("pv_to_battery_dc_kw");
    assert!(pv_to_batt > 0.0, "PV routed to the pack: {pv_to_batt}");
    // No load and no export allowance exceeded: the inverter injects nothing.
    assert!(
        ports.electrical.net_active_w().abs() < 1e-6,
        "an unloaded self-consuming hybrid with headroom exchanges nothing with the bus"
    );
}

#[test]
fn hybrid_serves_load_from_pv_without_grid_exchange() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 3_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("load");
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid step");
    // PV covers the 3 kW load: the battery's own contribution is -3 kW.
    let contribution = bat.telemetry().get("active_power_kw").expect("active");
    assert!(
        (contribution + 3_000.0).abs() < 1.0,
        "PV serves the load through the inverter: {contribution} W"
    );
}

#[test]
fn hybrid_grid_following_ceases_ac_and_dc_on_an_energized_island() {
    // IEEE 1547-2018 8.1.1: a grid-following hybrid ceases even when another
    // source energizes the island bus.
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, true, Some(1.0));
    let mut bat = make_hybrid(dc_pv, Some(false), &env);
    let mut ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid step");

    assert_eq!(
        ports.electrical.net_active_w(),
        0.0,
        "anti-islanding ceases AC"
    );
    assert_eq!(ports.electrical.reactive_power_var, 0.0);
    assert_eq!(
        bat.telemetry().get("dc_power_kw").expect("dc"),
        0.0,
        "no DC extraction"
    );
    assert!(
        bat.telemetry().get("curtailment_kw").expect("curtailment") > 0.0,
        "the available harvest is booked to curtailment"
    );
}

#[test]
fn hybrid_dead_bus_holds_zero_ac_dc_and_standby() {
    let dc_pv = dc_pv_config();
    // Utility out, no island source: the bus is dead.
    let env = hybrid_env(&dc_pv, 800.0, true, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    let mut ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid step");

    assert_eq!(ports.electrical.net_active_w(), 0.0);
    assert_eq!(ports.electrical.reactive_power_var, 0.0);
    assert_eq!(bat.telemetry().get("dc_power_kw").expect("dc"), 0.0);
    assert_eq!(
        bat.telemetry().get("standby_power_w").expect("standby"),
        0.0
    );
    assert_eq!(bat.telemetry().get("heater_power_w").expect("heater"), 0.0);
}

#[test]
fn hybrid_islanded_serves_load_without_exporting() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 400.0, true, Some(1.0));
    let mut bat = make_hybrid(dc_pv, None, &env);
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 4_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("load");
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid step");

    assert_eq!(
        bat.telemetry().get("pv_to_grid_kw").expect("pv_to_grid"),
        0.0
    );
    assert_eq!(
        bat.telemetry()
            .get("battery_to_grid_kw")
            .expect("batt_to_grid"),
        0.0
    );
    // PV plus pack discharge serve the load, nothing exports.
    assert!(
        bat.telemetry().get("active_power_kw").expect("active") < 0.0,
        "the islanded hybrid injects to serve the load"
    );
}

#[test]
fn ac_only_battery_keeps_the_base_descriptor_and_reinit_unregisters_hybrid_keys() {
    use hares_equipment::Equipment;

    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let config = hybrid_config(dc_pv, None);
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("hybrid init");
    let hybrid_fields = bat.descriptor().telemetry_fields.len();
    assert!(
        hybrid_fields > 29,
        "a hybrid declares the DC-bus channels: {hybrid_fields}"
    );
    assert_eq!(
        bat.telemetry().len(),
        hybrid_fields,
        "descriptor and telemetry agree"
    );
    assert!(
        bat.descriptor()
            .telemetry_fields
            .iter()
            .any(|f| f.name == "dc_power_kw")
    );

    // Re-init as AC-coupled: the descriptor returns to the base field set and
    // every hybrid channel is unregistered, leaving no NaN tombstone.
    let ac_config = battery_config();
    bat.init(&ac_config, &base_env()).expect("AC re-init");
    assert_eq!(bat.descriptor().telemetry_fields.len(), 32);
    assert_eq!(bat.telemetry().len(), 32);
    for key in ["dc_power_kw", "pv_to_battery_dc_kw", "iam_factor"] {
        assert!(
            bat.telemetry().get(key).is_none(),
            "{key} must be unregistered on an AC re-init"
        );
    }
    assert!(
        !bat.descriptor()
            .telemetry_fields
            .iter()
            .any(|f| f.name == "dc_power_kw"),
        "the AC descriptor drops the hybrid declarations"
    );
}

#[test]
fn hybrid_checkpoint_v5_is_refused_and_current_round_trips() {
    use hares_equipment::Equipment;

    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);

    // Move SOC and soiling away from their initial values.
    let mut ports = PortSlots::default();
    for _ in 0..20 {
        bat.step(&env, Duration::from_secs(900), &mut ports)
            .expect("step");
    }
    let saved = bat.save_state().expect("save");
    let soc_saved = bat.telemetry().get("soc").expect("soc");

    // A v5 blob is refused, not migrated.
    let mut v5 = saved.clone();
    v5[..4].copy_from_slice(&5u32.to_le_bytes());
    let err = bat.load_state(&v5).expect_err("a v5 blob is refused");
    assert!(err.to_string().contains("blob=5"), "{err}");

    // Step further, then restore and confirm bit-identical state.
    for _ in 0..10 {
        bat.step(&env, Duration::from_secs(900), &mut ports)
            .expect("step");
    }
    bat.load_state(&saved).expect("current restore");
    assert_eq!(bat.telemetry().get("soc").expect("soc"), soc_saved);

    // The next step after restore is deterministic against the saved state.
    let mut a = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut a)
        .expect("step");
    let soc_a = bat.telemetry().get("soc").expect("soc");
    bat.load_state(&saved).expect("current restore again");
    let mut b = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut b)
        .expect("step");
    assert_eq!(bat.telemetry().get("soc").expect("soc"), soc_a);
    assert_eq!(a.electrical.net_active_w(), b.electrical.net_active_w());
}

#[test]
fn hybrid_prepared_harvest_is_cleared_by_load_state() {
    use hares_equipment::Equipment;

    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    let saved = bat.save_state().expect("save");

    // Prepare a harvest, then restore: the ephemeral scratch must be cleared,
    // so the next step re-harvests rather than replaying it.
    bat.prepare_site_pv(&env, Duration::from_secs(900))
        .expect("prepare");
    bat.load_state(&saved).expect("restore");
    let mut ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");
    let soc = bat.telemetry().get("soc").expect("soc");
    assert!(soc > 0.5, "the re-harvest still charges: {soc}");
}

#[test]
fn hybrid_power_attribution_balances_against_net_consumption() {
    use hares_equipment::Equipment;

    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 1_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("load");
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    let attr = bat.power_attribution().expect("hybrid attribution");
    let net = bat
        .core_output()
        .flows
        .electric_w
        .expect("electric")
        .net_consumption_w();
    assert!(
        (attr.primary_ac_w - attr.dc_pv_ac_generation_w - net).abs() < 1e-9,
        "primary - dc_pv_ac must equal net consumption: {} - {} vs {net}",
        attr.primary_ac_w,
        attr.dc_pv_ac_generation_w
    );
}

#[test]
fn hybrid_optical_telemetry_is_conditional() {
    use hares_equipment::Equipment;
    use hares_equipment::{PvBifacialConfig, PvIamConfig};

    // IAM only: `iam_factor` is declared, the rear channel is not.
    let mut dc_pv = dc_pv_config();
    dc_pv.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let config = hybrid_config(dc_pv, None);
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    assert!(
        bat.descriptor()
            .telemetry_fields
            .iter()
            .any(|f| f.name == "iam_factor"),
        "an active IAM declares iam_factor"
    );
    assert!(
        !bat.descriptor()
            .telemetry_fields
            .iter()
            .any(|f| f.name == "rear_irradiance_w_m2"),
        "a monofacial array declares no rear channel"
    );
    assert_eq!(
        bat.telemetry().len(),
        bat.descriptor().telemetry_fields.len()
    );

    // IAM + bifacial: both conditional channels are declared.
    let mut dc_pv = dc_pv_config();
    dc_pv.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    dc_pv.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 1.0,
    });
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let config = hybrid_config(dc_pv, None);
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    for key in ["iam_factor", "rear_irradiance_w_m2"] {
        assert!(
            bat.descriptor()
                .telemetry_fields
                .iter()
                .any(|f| f.name == key),
            "an active optical model declares {key}"
        );
    }
    assert_eq!(
        bat.telemetry().len(),
        bat.descriptor().telemetry_fields.len()
    );
    // The battery's own cell temperature channel is preserved, never aliased
    // to the PV module temperature.
    assert!(
        bat.descriptor()
            .telemetry_fields
            .iter()
            .any(|f| f.name == "cell_temp_c")
    );

    let plain = hybrid_config(dc_pv_config(), None);
    bat.init(&plain, &env).expect("re-init without optics");
    for key in ["iam_factor", "rear_irradiance_w_m2"] {
        assert!(
            !bat.descriptor()
                .telemetry_fields
                .iter()
                .any(|f| f.name == key),
            "re-init without optics drops {key}"
        );
        assert!(
            bat.telemetry().get(key).is_none(),
            "re-init without optics unregisters {key} without a tombstone"
        );
    }
    assert_eq!(
        bat.telemetry().len(),
        bat.descriptor().telemetry_fields.len()
    );
}

#[test]
fn hybrid_and_standalone_pv_declare_the_shared_keys_identically() {
    use hares_equipment::Equipment;
    use hares_equipment::pv::PV;
    use hares_equipment::{PvBifacialConfig, PvIamConfig};

    let mut dc_pv = dc_pv_config();
    dc_pv.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    dc_pv.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 1.0,
    });
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let hconfig = hybrid_config(dc_pv, None);
    let mut bat = Battery::new(hconfig.clone());
    bat.init(&hconfig, &env).expect("hybrid init");

    let pv_json = serde_json::json!({
        "capacity_w": 5000.0,
        "tilt_deg": 30.0,
        "azimuth_deg": 180.0,
        "surface_resolution_deg": 5.0,
        "inverter_efficiency": 0.97,
        "inverter_capacity_w": 5000.0,
        "iam": {"model": "martin_ruiz", "a_r": 0.16},
        "bifacial": {
            "model": "opposite_surface",
            "bifaciality_factor": 0.8,
            "rear_obstruction_factor": 1.0
        },
    });
    let pv_cfg = EquipmentConfig::with_payload(
        "PV".to_string(),
        "PV".to_string(),
        ConfigPayload::Typed {
            type_name: "PV".to_string(),
            version: 1,
            data: pv_json,
        },
    );
    let mut pv = PV::new(pv_cfg.clone());
    pv.init(&pv_cfg, &env).expect("pv init");

    for key in [
        "dc_power_kw",
        "inverter_clipping_kw",
        "curtailment_kw",
        "irradiance_w_m2",
        "soiling_ratio",
        "shading_factor",
        "iam_factor",
        "rear_irradiance_w_m2",
    ] {
        let hybrid_field = bat
            .descriptor()
            .telemetry_fields
            .iter()
            .find(|f| f.name == key)
            .unwrap_or_else(|| panic!("the hybrid must declare {key}"));
        let pv_field = pv
            .descriptor()
            .telemetry_fields
            .iter()
            .find(|f| f.name == key)
            .unwrap_or_else(|| panic!("the standalone PV must declare {key}"));
        assert_eq!(
            hybrid_field, pv_field,
            "the shared key {key} must declare identically for a hybrid and a standalone PV"
        );
    }
}

#[test]
fn hybrid_soiling_state_survives_the_checkpoint() {
    use hares_equipment::Equipment;
    use hares_equipment::pv::soiling::SoilingConfig;

    let mut dc_pv = dc_pv_config();
    dc_pv.soiling = Some(SoilingConfig::default());
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);

    // Accumulate soiling over several dry steps.
    let mut ports = PortSlots::default();
    for _ in 0..30 {
        bat.step(&env, Duration::from_secs(3600), &mut ports)
            .expect("step");
    }
    let saved = bat.save_state().expect("save");

    // Capture a rainy step immediately after the save, then mutate further.
    let mut rainy = env.clone();
    rainy.weather.rainfall_m = 0.001;
    let mut expected_ports = PortSlots::default();
    bat.step(&rainy, Duration::from_secs(3600), &mut expected_ports)
        .expect("rainy step");
    let ratio_next = bat.telemetry().get("soiling_ratio").expect("soiling");
    let expected_state = bat.save_state().expect("save after rainy step");
    let expected_power = expected_ports.electrical.net_active_w();
    for _ in 0..30 {
        bat.step(&env, Duration::from_secs(3600), &mut ports)
            .expect("step");
    }

    // Restore and re-step: the rainy soiling trajectory and complete
    // checkpoint resume bit-identically.
    bat.load_state(&saved).expect("restore");
    let mut ports_after = PortSlots::default();
    bat.step(&rainy, Duration::from_secs(3600), &mut ports_after)
        .expect("restored rainy step");
    let ratio_after = bat.telemetry().get("soiling_ratio").expect("soiling");
    assert_eq!(
        ratio_after, ratio_next,
        "the restored soiling trajectory must resume bit-identically"
    );
    assert_eq!(
        ports_after.electrical.net_active_w().to_bits(),
        expected_power.to_bits()
    );
    assert_eq!(bat.save_state().expect("restored save"), expected_state);
}

#[test]
fn hybrid_pv_orientations_include_the_opposite_rear_surface() {
    use hares_equipment::Equipment;
    use hares_equipment::PvBifacialConfig;

    let mut dc_pv = dc_pv_config();
    dc_pv.attached_boundary_id = Some(7);
    dc_pv.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 1.0,
    });
    let expected = dc_pv
        .as_harvest_spec()
        .irradiance_orientations("Battery")
        .expect("orientations");
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let config = hybrid_config(dc_pv, None);
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");

    let orientations = bat.pv_orientations();
    assert_eq!(
        orientations.len(),
        expected.len(),
        "front plus the opposite-facing rear"
    );
    for (got, want) in orientations.iter().zip(expected.iter()) {
        assert_eq!(got.surface_id, want.surface_id);
        assert!((got.tilt_deg - want.tilt_deg).abs() < 1e-9);
        assert!((got.azimuth_deg - want.azimuth_deg).abs() < 1e-9);
    }
    assert_eq!(
        bat.pv_roof_attachments(),
        vec![(7, 5000.0)],
        "the roof attachment carries the boundary and collector capacity"
    );
}

#[test]
fn hybrid_inverter_ac_power_never_exceeds_the_shared_limit() {
    use hares_equipment::Equipment;

    // 15 kW DC, 3 kW load, 2 kW pack, 5 kW inverter: PV serves the load,
    // charges the pack and exports up to the inverter ceiling; the rest clips.
    let mut dc_pv = dc_pv_config();
    dc_pv.capacity_w = 15000.0;
    let env = hybrid_env(&dc_pv, 1000.0, false, None);
    let config = EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5000.0),
            max_charge_w: 2000.0,
            max_discharge_w: 2000.0,
            ..base_battery_config()
        },
    )
    .unwrap();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");

    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 3_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("load");
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    let p_inv_ac = bat.telemetry().get("active_power_kw").expect("active");
    assert!(
        p_inv_ac.abs() <= 5000.0 + 1e-6,
        "the shared inverter carries at most its AC limit: {p_inv_ac} W"
    );
    // P_port = P_inv_ac + standby + heater (both zero in this config).
    let standby = bat.telemetry().get("standby_power_w").expect("standby");
    let heater = bat.telemetry().get("heater_power_w").expect("heater");
    assert!(
        (ports.electrical.net_active_w() - (3_000.0 + p_inv_ac)).abs() < 1e-6,
        "P_port = P_inv_ac + standby + heater"
    );
    assert_eq!(standby + heater, 0.0);
    assert!(
        bat.telemetry().get("inverter_clipping_kw").expect("clip") > 0.0,
        "the inverter ceiling clips the surplus DC"
    );
}

#[test]
fn hybrid_pv_charge_takes_priority_over_grid_charge() {
    use hares_equipment::Equipment;

    // PV alone fills the tight pack; the grid contributes nothing.
    let mut dc_pv = dc_pv_config();
    dc_pv.capacity_w = 5000.0;
    let env = hybrid_env(&dc_pv, 1000.0, false, None);
    let config = EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5000.0),
            max_charge_w: 2000.0,
            max_discharge_w: 2000.0,
            initial_soc: Some(0.949),
            ..base_battery_config()
        },
    )
    .unwrap();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 5_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");

    let mut ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert_eq!(
        bat.telemetry().get("grid_to_battery_kw").expect("grid"),
        0.0,
        "the grid does not charge while PV fills the pack cap"
    );
    assert!(
        bat.telemetry().get("pv_to_battery_dc_kw").expect("pv") > 0.0,
        "PV charges the pack"
    );
    assert!(
        bat.telemetry()
            .get("battery_withhold_kw")
            .expect("withhold")
            > 0.0,
        "the request beyond the pack cap is withheld"
    );
}

#[test]
fn hybrid_grid_charging_does_not_double_count_the_dc_dc_efficiency() {
    use hares_equipment::Equipment;

    // Two nighttime grid charges that differ only in dc_dc_efficiency must
    // store the same energy: the DC/DC efficiency governs PV-to-cell only.
    let mut socs = Vec::new();
    for dc_dc in [0.99, 0.5] {
        let dc_pv = dc_pv_config();
        // Night: no irradiance, so the grid is the only charge source.
        let env = hybrid_env(&dc_pv, 0.0, false, None);
        let config = EquipmentConfig::from_typed(
            "Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                dc_pv: Some(dc_pv),
                inverter_ac_limit_w: Some(5000.0),
                dc_dc_efficiency: Some(dc_dc),
                charge_efficiency: Some(0.9),
                discharge_efficiency: Some(0.9),
                inverter_efficiency: Some(0.97),
                ..base_battery_config()
            },
        )
        .unwrap();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 1_000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("charge");
        let before = bat.telemetry().get("soc").expect("soc");
        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(3600), &mut ports)
            .expect("step");
        socs.push(bat.telemetry().get("soc").expect("soc") - before);
    }
    assert_eq!(
        socs[0], socs[1],
        "the DC/DC efficiency must not scale grid charging: {socs:?}"
    );
    // AC -> cell uses charge_efficiency (0.9), not inverter * charge.
    let expected_soc_gain = (1000.0 * 0.9 * 3600.0) / (13.5 * 3.6e6);
    assert!(
        (socs[0] - expected_soc_gain).abs() < 0.002,
        "grid charge stores AC * charge_efficiency: {} vs {expected_soc_gain}",
        socs[0]
    );
}

#[test]
fn hybrid_apparent_power_clamp_limits_reactive_power() {
    use hares_equipment::Equipment;

    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 4_000.0,
        reactive_power_var: Some(10_000.0),
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    let q = bat.telemetry().get("reactive_power_kvar").expect("q");
    let q_max = (5000.0_f64.powi(2) - 4000.0_f64.powi(2)).sqrt();
    assert!(
        q.abs() <= q_max + 1e-6,
        "Q is clamped to sqrt(S^2 - P^2): {q} vs {q_max}"
    );
}

#[test]
fn hybrid_self_consumption_absorbs_ac_surplus() {
    for (outage, island_bus_pu, solar_only_charging) in
        [(false, None, false), (true, Some(1.0), true)]
    {
        let dc_pv = dc_pv_config();
        let env = hybrid_env(&dc_pv, 0.0, outage, island_bus_pu);
        let mut bat = make_hybrid(dc_pv, None, &env);
        bat.apply_control(&ControlSignal::SelfConsumption {
            enabled: true,
            solar_only_charging,
        })
        .expect("self-consumption");
        let soc_before = bat.telemetry().get("soc").expect("soc");
        let mut ports = PortSlots::default();
        ports
            .accumulate(&PortContribution::Electrical {
                active_power_w: -2_000.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .expect("AC surplus");

        bat.step(&env, Duration::from_secs(900), &mut ports)
            .expect("step");

        assert!(
            (bat.telemetry().get("active_power_kw").expect("active") - 2_000.0).abs() < 1e-6,
            "self-consumption absorbs the AC surplus with outage={outage}"
        );
        assert!(
            bat.telemetry().get("soc").expect("soc") > soc_before,
            "the absorbed surplus charges the pack with outage={outage}"
        );
    }
}

#[test]
fn hybrid_self_consumption_combines_dc_and_ac_surplus() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: -1_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("AC surplus");

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert!(
        bat.telemetry()
            .get("pv_to_battery_dc_kw")
            .expect("PV charge")
            > 0.0
    );
    assert_eq!(
        bat.telemetry().get("active_power_kw"),
        Some(1_000.0),
        "remaining pack capability absorbs the AC surplus after DC PV"
    );
    assert_eq!(
        bat.telemetry().get("grid_to_battery_kw"),
        Some(0.0),
        "the AC surplus is on-site generation, not utility import"
    );
}

#[test]
fn hybrid_grid_charge_respects_the_shared_inverter_limit() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, false, None);
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(1_000.0),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 5_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");
    let mut ports = PortSlots::default();

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert!(
        (bat.telemetry().get("active_power_kw").expect("active") - 1_000.0).abs() < 1e-6,
        "rectification is capped by the shared inverter"
    );
}

#[test]
fn hybrid_import_limit_does_not_throttle_dc_solar_charging() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 1_000.0, false, None);
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            import_limit_w: Some(500.0),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 5_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");
    let mut ports = PortSlots::default();

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert!(
        bat.telemetry()
            .get("pv_to_battery_dc_kw")
            .expect("PV charge")
            > 1_000.0,
        "the grid import cap must not limit the DC/DC solar charge path"
    );
    assert!(
        (bat.telemetry()
            .get("grid_to_battery_kw")
            .expect("grid charge")
            - 500.0)
            .abs()
            < 1e-6,
        "only the AC shortfall is limited to 500 W"
    );
}

#[test]
fn hybrid_import_limit_does_not_throttle_ac_surplus_charging() {
    for (outage, island_bus_pu) in [(false, None), (true, Some(1.0))] {
        let dc_pv = dc_pv_config();
        let env = hybrid_env(&dc_pv, 0.0, outage, island_bus_pu);
        let mut bat = make_hybrid_with_config(
            BatteryConfig {
                backed_buses: None,
                dc_pv: Some(dc_pv),
                inverter_ac_limit_w: Some(5_000.0),
                import_limit_w: Some(500.0),
                ..base_battery_config()
            },
            &env,
        );
        let mut ports = PortSlots::default();
        ports
            .accumulate(&PortContribution::Electrical {
                active_power_w: -2_000.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .expect("AC surplus");

        bat.step(&env, Duration::from_secs(900), &mut ports)
            .expect("step");

        assert_eq!(
            bat.telemetry().get("active_power_kw"),
            Some(2_000.0),
            "on-site AC surplus is not utility import (outage={outage})"
        );
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(
            bat.telemetry().get("grid_to_battery_kw"),
            Some(0.0),
            "on-site AC absorption must not be reported as utility import (outage={outage})"
        );
    }
}

#[test]
fn hybrid_ac_surplus_is_used_before_the_limited_utility_import() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, false, None);
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            import_limit_w: Some(500.0),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 5_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: -2_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("AC surplus");

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert_eq!(
        bat.telemetry().get("grid_to_battery_kw"),
        Some(500.0),
        "only the 500 W utility shortfall is reported as grid charging"
    );
    assert_eq!(
        ports.electrical.net_active_w(),
        500.0,
        "only the shortfall is imported from the utility"
    );
}

#[test]
fn hybrid_grid_following_ceases_auxiliary_and_reactive_power() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, true, Some(1.0));
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            grid_forming: Some(false),
            standby_power_w: Some(20.0),
            heater_power_w: Some(100.0),
            heater_threshold_c: Some(30.0),
            initial_cell_temp_c: Some(25.0),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: Some(500.0),
        min_soc: None,
        max_soc: None,
    })
    .expect("reactive setpoint");
    let mut ports = PortSlots::default();

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert_eq!(ports.electrical.net_active_w(), 0.0);
    assert_eq!(ports.electrical.reactive_power_var, 0.0);
    assert_eq!(bat.telemetry().get("standby_power_w"), Some(0.0));
    assert_eq!(bat.telemetry().get("heater_power_w"), Some(0.0));
    let attr = bat.power_attribution().expect("attribution");
    let net = bat
        .core_output()
        .flows
        .electric_w
        .expect("electric")
        .net_consumption_w();
    assert_eq!(attr.primary_ac_w - attr.dc_pv_ac_generation_w, net);
}

#[test]
fn hybrid_discharge_respects_the_cold_pack_derate() {
    for (cell_temp_c, expected_w) in [(-10.0, -1_000.0), (-30.0, 0.0)] {
        let dc_pv = dc_pv_config();
        let env = hybrid_env(&dc_pv, 0.0, false, None);
        let mut bat = make_hybrid_with_config(
            BatteryConfig {
                backed_buses: None,
                dc_pv: Some(dc_pv),
                inverter_ac_limit_w: Some(5_000.0),
                initial_cell_temp_c: Some(cell_temp_c),
                min_discharge_temp_c: Some(-20.0),
                full_power_temp_c: Some(10.0),
                ..base_battery_config()
            },
            &env,
        );
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3_000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("discharge setpoint");
        let mut ports = PortSlots::default();

        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");

        let actual_w = bat.telemetry().get("active_power_kw").expect("active");
        assert!(
            (actual_w - expected_w).abs() < 1e-6,
            "cell temperature {cell_temp_c} C must derate discharge to {expected_w} W, got {actual_w} W"
        );
    }
}

#[test]
fn hybrid_soc_update_uses_temperature_derated_capacity() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, false, None);
    let capacity_j = 13.5 * 3.6e6;
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            initial_cell_temp_c: Some(-10.0),
            min_charge_temp_c: Some(-30.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            inverter_efficiency: Some(1.0),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 100.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");
    let soc_before = bat.telemetry().get("soc").expect("soc");
    let mut ports = PortSlots::default();

    bat.step(&env, Duration::from_secs(3600), &mut ports)
        .expect("step");

    let derate = hares_equipment::battery::CapacityDerateModel::default().evaluate(-10.0);
    let expected_delta = 100.0 * 3600.0 / (capacity_j * derate);
    let actual_delta = bat.telemetry().get("soc").expect("soc") - soc_before;
    assert!(
        (actual_delta - expected_delta).abs() < 1e-12,
        "SOC uses the temperature-derated capacity: {actual_delta} vs {expected_delta}"
    );
}

#[test]
fn hybrid_frequency_droop_respects_export_rule_and_inverter_limit() {
    use hares_equipment::{Der1547Category, Der1547Settings};

    for (rule, inverter_limit_w, expected_w) in [
        ("Disabled", 5_000.0, 0.0),
        ("Unrestricted", 1_000.0, -1_000.0),
    ] {
        let dc_pv = dc_pv_config();
        let mut env = hybrid_env(&dc_pv, 0.0, false, None);
        env.grid.frequency_hz = 59.0;
        let mut bat = make_hybrid_with_config(
            BatteryConfig {
                backed_buses: None,
                dc_pv: Some(dc_pv),
                inverter_ac_limit_w: Some(inverter_limit_w),
                grid_export_rule: Some(rule.to_string()),
                der_1547: Some(Der1547Settings {
                    category: Some(Der1547Category::CatII),
                    grid_code: None,
                    overrides: None,
                    volt_var: None,
                    volt_watt: None,
                    priority: None,
                }),
                ..base_battery_config()
            },
            &env,
        );
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -900.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("discharge setpoint");
        let mut ports = PortSlots::default();

        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");

        let actual_w = bat.telemetry().get("active_power_kw").expect("active");
        assert!(
            (actual_w - expected_w).abs() < 1e-6,
            "rule {rule} and {inverter_limit_w} W inverter must deliver {expected_w} W, got {actual_w} W"
        );
    }
}

#[test]
fn hybrid_frequency_boost_from_charging_preserves_one_way_flow() {
    use hares_equipment::{Der1547Category, Der1547Settings};

    // The 59 Hz reference reduces the 4 kW charge without crossing zero, and
    // reverses the 500 W charge into export. Neither may retain the original
    // rectification leg while adding battery discharge.
    for (charge_w, expected_w) in [
        (4_000.0, 2_393.3333333333335),
        (500.0, -1_106.6666666666667),
    ] {
        let dc_pv = dc_pv_config();
        let mut env = hybrid_env(&dc_pv, 0.0, false, None);
        env.grid.frequency_hz = 59.0;
        let mut bat = make_hybrid_with_config(
            BatteryConfig {
                backed_buses: None,
                dc_pv: Some(dc_pv),
                inverter_ac_limit_w: Some(5_000.0),
                der_1547: Some(Der1547Settings {
                    category: Some(Der1547Category::CatII),
                    grid_code: None,
                    overrides: None,
                    volt_var: None,
                    volt_watt: None,
                    priority: None,
                }),
                ..base_battery_config()
            },
            &env,
        );
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: charge_w,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("charge setpoint");
        let mut ports = PortSlots::default();

        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");

        let actual_w = bat.telemetry().get("active_power_kw").expect("active");
        assert!(
            (actual_w - expected_w).abs() < 1e-9,
            "charge {charge_w} W must follow the one-way reference {expected_w} W, got {actual_w} W"
        );
        let rectified_w = bat
            .telemetry()
            .get("grid_to_battery_kw")
            .expect("AC charge");
        let exported_w = bat
            .telemetry()
            .get("battery_to_grid_kw")
            .expect("battery export")
            * 0.97;
        assert!(
            rectified_w == 0.0 || exported_w == 0.0,
            "rectification and battery export cannot coexist: {rectified_w} W and {exported_w} W"
        );
    }
}

#[test]
fn hybrid_over_frequency_reference_can_increase_charging() {
    use hares_equipment::{Der1547Category, Der1547Settings};

    let dc_pv = dc_pv_config();
    let mut env = hybrid_env(&dc_pv, 0.0, false, None);
    env.grid.frequency_hz = 61.0;
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            der_1547: Some(Der1547Settings {
                category: Some(Der1547Category::CatII),
                grid_code: None,
                overrides: None,
                volt_var: None,
                volt_watt: None,
                priority: None,
            }),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 500.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");
    let mut ports = PortSlots::default();

    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("step");

    let actual_w = bat.telemetry().get("active_power_kw").expect("active");
    assert!(
        (actual_w - 2_106.6666666666665).abs() < 1e-9,
        "the over-frequency reference must increase absorption, got {actual_w} W"
    );
    assert_eq!(bat.telemetry().get("battery_to_grid_kw"), Some(0.0));
}

#[test]
fn hybrid_der_trip_ceases_ac_vars_and_dc_extraction() {
    use hares_equipment::{Der1547Category, Der1547Settings};

    let dc_pv = dc_pv_config();
    let mut env = hybrid_env(&dc_pv, 800.0, false, None);
    env.grid.voltage_pu = 0.6;
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            der_1547: Some(Der1547Settings {
                category: Some(Der1547Category::CatII),
                grid_code: None,
                overrides: None,
                volt_var: None,
                volt_watt: None,
                priority: None,
            }),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: Some(500.0),
        min_soc: None,
        max_soc: None,
    })
    .expect("reactive setpoint");
    let mut ports = PortSlots::default();

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert_eq!(bat.telemetry().get("der1547_tripped"), Some(1.0));
    assert_eq!(ports.electrical.net_active_w(), 0.0);
    assert_eq!(ports.electrical.reactive_power_var, 0.0);
    assert_eq!(bat.telemetry().get("dc_power_kw"), Some(0.0));
    assert!(
        bat.telemetry().get("curtailment_kw").expect("curtailment") > 0.0,
        "the unavailable harvest is curtailed while tripped"
    );
}

#[test]
fn hybrid_reinit_discards_prepared_harvest_and_attribution() {
    let dc_pv = dc_pv_config();
    let day = hybrid_env(&dc_pv, 800.0, false, None);
    let night = hybrid_env(&dc_pv, 0.0, false, None);
    let config = hybrid_config(dc_pv, None);
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &day).expect("day init");
    let mut ports = PortSlots::default();
    bat.step(&day, Duration::from_secs(900), &mut ports)
        .expect("day step");
    assert!(bat.power_attribution().is_some());
    bat.prepare_site_pv(&day, Duration::from_secs(900))
        .expect("prepare");

    bat.init(&config, &night).expect("night re-init");
    assert!(bat.power_attribution().is_none());
    let mut ports = PortSlots::default();
    bat.step(&night, Duration::from_secs(900), &mut ports)
        .expect("night step");
    assert_eq!(bat.telemetry().get("dc_available_kw"), Some(0.0));
    assert_eq!(bat.telemetry().get("soc"), Some(0.5));
}

#[test]
fn hybrid_export_limit_does_not_throttle_local_load() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, false, None);
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            export_limit_w: Some(0.0),
            ..base_battery_config()
        },
        &env,
    );
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 3_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("local load");

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert_eq!(
        bat.telemetry().get("battery_to_load_kw"),
        Some(3_000.0 / 0.97),
        "the device export ceiling must not disable discharge serving local load"
    );
    assert_eq!(bat.telemetry().get("battery_to_grid_kw"), Some(0.0));
}

#[test]
fn ac_battery_site_export_allowance_limits_only_export() {
    for (persistent_limit_w, site_limit_w, expected_w) in
        [(5_000.0, 500.0, -2_500.0), (1_000.0, 1_500.0, -1_000.0)]
    {
        let config = EquipmentConfig::from_typed(
            "Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                export_limit_w: Some(persistent_limit_w),
                ..base_battery_config()
            },
        )
        .expect("battery config");
        let env = base_env();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -4_000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("discharge setpoint");
        bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
            max_ac_export_w: site_limit_w,
            ..Default::default()
        })
        .expect("site allowance");
        let mut ports = PortSlots::default();
        ports
            .accumulate(&PortContribution::Electrical {
                active_power_w: 2_000.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .expect("local load");

        bat.step(&env, Duration::from_secs(900), &mut ports)
            .expect("step");

        assert!(
            (bat.telemetry().get("active_power_kw").expect("active") - expected_w).abs() < 1e-6,
            "2 kW local load plus the tighter of {persistent_limit_w} W persistent and {site_limit_w} W site export limits"
        );
    }
}

#[test]
fn ac_battery_site_export_allowance_lasts_only_one_step() {
    let config = battery_config();
    let env = base_env();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("discharge setpoint");
    bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
        max_ac_export_w: 0.0,
        ..Default::default()
    })
    .expect("zero site allowance");

    let mut capped = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut capped)
        .expect("capped step");
    assert_eq!(capped.electrical.net_active_w(), 0.0);

    let mut following = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut following)
        .expect("following step");
    assert!(
        (following.electrical.net_active_w() + 4_000.0).abs() < 1e-6,
        "the one-step allowance must not suppress later discharge: {} W",
        following.electrical.net_active_w()
    );
}

#[test]
fn ac_battery_local_net_bounds_discharge_to_the_metred_load() {
    // The coordinator's ZIP-adjusted local net (1.8 kW) caps the discharge,
    // not the raw 2 kW port load: the setpoint clamps to 1.8 kW and the raw
    // load's 200 W ZIP gap stays as import.
    let config = EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        base_battery_config(),
    )
    .expect("battery config");
    let env = base_env();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("discharge setpoint");
    bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
        max_ac_export_w: 0.0,
        local_net_w: Some(1_800.0),
        ..Default::default()
    })
    .expect("site allowance");
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 2_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("local load");

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    assert!(
        (bat.telemetry().get("active_power_kw").expect("active") + 1_800.0).abs() < 1e-6,
        "the discharge is bounded by the metered local net, got {:?}",
        bat.telemetry().get("active_power_kw")
    );
}

#[test]
fn ac_battery_site_export_allowance_preserves_local_load_under_frequency() {
    use hares_equipment::{Der1547Category, Der1547Settings};

    let config = EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        BatteryConfig {
            backed_buses: None,
            export_limit_w: Some(5_000.0),
            der_1547: Some(Der1547Settings {
                category: Some(Der1547Category::CatII),
                grid_code: None,
                overrides: None,
                volt_var: None,
                volt_watt: None,
                priority: None,
            }),
            ..base_battery_config()
        },
    )
    .expect("battery config");
    let mut env = base_env();
    env.grid.frequency_hz = 59.0;
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("discharge setpoint");
    bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
        max_ac_export_w: 500.0,
        ..Default::default()
    })
    .expect("site allowance");
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 2_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("local load");

    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert!(
        (bat.telemetry().get("active_power_kw").expect("active") + 2_500.0).abs() < 1e-6,
        "frequency response preserves 2 kW local service plus the 500 W export allowance"
    );
}

#[test]
fn hybrid_site_export_allowances_last_only_one_step() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, false, None);
    let mut bat = make_hybrid(dc_pv, None, &env);
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("discharge setpoint");
    bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
        max_ac_export_w: 0.0,
        max_dc_pv_export_w: 0.0,
        max_batt_discharge_export_w: 0.0,
        local_net_w: None,
        bypass_downstream: None,
        upstream_island_surplus_w: None,
    })
    .expect("zero site allowances");

    let mut capped = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut capped)
        .expect("capped step");
    assert_eq!(capped.electrical.net_active_w(), 0.0);

    let mut following = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut following)
        .expect("following step");
    assert!(
        (following.electrical.net_active_w() + 4_000.0).abs() < 1e-6,
        "the one-step allowances must not suppress later discharge: {} W",
        following.electrical.net_active_w()
    );
}

#[test]
fn hybrid_site_export_allowances_are_ephemeral_and_clear_on_restore() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            export_limit_w: Some(1_000.0),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("discharge setpoint");
    let saved = bat.save_state().expect("save");
    bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
        max_ac_export_w: 0.0,
        max_dc_pv_export_w: 0.0,
        max_batt_discharge_export_w: 0.0,
        local_net_w: None,
        bypass_downstream: None,
        upstream_island_surplus_w: None,
    })
    .expect("zero site allowances");
    assert_eq!(
        bat.save_state().expect("save with site allowances"),
        saved,
        "ephemeral allowances do not alter checkpointed state"
    );
    bat.prepare_site_pv(&env, Duration::from_secs(900))
        .expect("prepare");
    let mut capped_ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut capped_ports)
        .expect("capped step");
    assert_eq!(capped_ports.electrical.net_active_w(), 0.0);
    assert_eq!(bat.telemetry().get("pv_to_grid_kw"), Some(0.0));
    assert_eq!(bat.telemetry().get("battery_to_grid_kw"), Some(0.0));

    bat.load_state(&saved).expect("restore clears scratch");
    let mut resumed_ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut resumed_ports)
        .expect("resumed step");
    assert!(bat.telemetry().get("pv_to_grid_kw").expect("PV export") > 0.0);
    let battery_export_dc_w = bat
        .telemetry()
        .get("battery_to_grid_kw")
        .expect("battery export");
    assert!(
        (battery_export_dc_w - 1_000.0 / 0.97).abs() < 1e-9,
        "the persistent 1000 W AC device limit applies after scratch clears: {battery_export_dc_w} W DC"
    );
    let resumed_state = bat.save_state().expect("resumed save");
    let resumed_power = resumed_ports.electrical.net_active_w();

    bat.load_state(&saved).expect("second restore");
    let mut replayed_ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut replayed_ports)
        .expect("replayed step");
    assert_eq!(
        replayed_ports.electrical.net_active_w().to_bits(),
        resumed_power.to_bits()
    );
    assert_eq!(bat.save_state().expect("replayed save"), resumed_state);
}

#[test]
fn hybrid_prepare_then_step_matches_a_direct_step() {
    use hares_equipment::Equipment;
    use hares_equipment::pv::soiling::SoilingConfig;

    let mut dc_pv = dc_pv_config();
    dc_pv.soiling = Some(SoilingConfig::default());
    let env = hybrid_env(&dc_pv, 800.0, false, None);

    let config = hybrid_config(dc_pv, None);
    let mut direct = Battery::new(config.clone());
    direct.init(&config, &env).expect("init");
    let mut p1 = PortSlots::default();
    direct
        .step(&env, Duration::from_secs(3600), &mut p1)
        .expect("step");

    let mut prepared = Battery::new(config.clone());
    prepared.init(&config, &env).expect("init");
    prepared
        .prepare_site_pv(&env, Duration::from_secs(3600))
        .expect("prepare");
    let mut p2 = PortSlots::default();
    prepared
        .step(&env, Duration::from_secs(3600), &mut p2)
        .expect("step");

    assert_eq!(
        direct.telemetry().get("soiling_ratio"),
        prepared.telemetry().get("soiling_ratio"),
        "prepare advances soiling exactly once; the step does not re-harvest"
    );
    assert_eq!(
        direct.telemetry().get("dc_power_kw"),
        prepared.telemetry().get("dc_power_kw")
    );
    assert_eq!(p1.electrical.net_active_w(), p2.electrical.net_active_w());
}

#[test]
fn hybrid_unavailable_period_power_outage_idles_pack_but_keeps_pv_running() {
    use hares_equipment::Equipment;

    // HPXML Power Outage unavailable period zeroes only battery charge/discharge
    // rows; the bus stays energized and integrated PV keeps harvesting and
    // delivering power while the pack stays idle.
    let dc_pv = dc_pv_config();
    let mut env = hybrid_env(&dc_pv, 800.0, false, None);
    env.unavailable_periods.power_outage = true;
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            standby_power_w: Some(25.0),
            self_discharge_pct_per_day: Some(0.0),
            ..base_battery_config()
        },
        &env,
    );
    let soc_before = bat.telemetry().get("soc").expect("soc");

    bat.prepare_site_pv(&env, Duration::from_secs(900))
        .expect("prepare");
    let prepared_avail = bat
        .prepared_pv_availability_w()
        .expect("prepared availability");
    assert!(
        prepared_avail > 0.0,
        "unavailable period must not zero hybrid PV availability: {prepared_avail}"
    );

    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: 1_000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })
        .expect("local load");

    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    let dc_avail = bat
        .telemetry()
        .get("dc_available_kw")
        .expect("dc_available");
    let dc_extracted = bat.telemetry().get("dc_power_kw").expect("dc_power");
    let pv_to_load = bat.telemetry().get("pv_to_load_kw").expect("pv_to_load");
    let pv_to_grid = bat.telemetry().get("pv_to_grid_kw").expect("pv_to_grid");
    let pv_to_pack = bat
        .telemetry()
        .get("pv_to_battery_dc_kw")
        .expect("pv_to_battery");
    let batt_to_load = bat
        .telemetry()
        .get("battery_to_load_kw")
        .expect("battery_to_load");
    let batt_to_grid = bat
        .telemetry()
        .get("battery_to_grid_kw")
        .expect("battery_to_grid");
    let grid_to_batt = bat
        .telemetry()
        .get("grid_to_battery_kw")
        .expect("grid_to_battery");
    let clip = bat.telemetry().get("inverter_clipping_kw").expect("clip");
    let curtail = bat.telemetry().get("curtailment_kw").expect("curtailment");

    assert!(dc_avail > 0.0, "daytime irradiance must produce DC harvest");
    assert_eq!(
        dc_extracted, dc_avail,
        "inverter stays online and extracts full DC harvest"
    );
    assert!(
        pv_to_load > 0.0 && pv_to_grid > 0.0,
        "PV serves local load ({pv_to_load} W DC) and exports surplus ({pv_to_grid} W DC)"
    );
    assert_eq!(pv_to_pack, 0.0, "pack must not charge during power_outage");
    assert_eq!(batt_to_load, 0.0, "pack must not discharge to load");
    assert_eq!(batt_to_grid, 0.0, "pack must not discharge to grid");
    assert_eq!(grid_to_batt, 0.0, "pack must not charge from grid");
    assert_eq!(curtail, 0.0, "unconstrained PV must not be curtailed");
    assert_eq!(
        bat.telemetry().get("soc"),
        Some(soc_before),
        "pack SOC must stay unchanged with zero self-discharge"
    );
    assert_eq!(
        bat.telemetry().get("standby_power_w"),
        Some(25.0),
        "energized bus keeps standby supply active"
    );
    let harvest_sum = pv_to_load + pv_to_pack + pv_to_grid + clip + curtail;
    assert!(
        (dc_avail - harvest_sum).abs() < 1e-9,
        "harvest conservation violated: {dc_avail} vs {harvest_sum}"
    );
    let attr = bat.power_attribution().expect("attribution");
    assert_eq!(attr.dc_pv_to_battery_w, 0.0);
    assert!(attr.dc_pv_ac_generation_w > 1_000.0);
    assert_eq!(attr.primary_ac_w, 25.0);
}

#[test]
fn hybrid_power_limit_constrains_integrated_pv_delivery_and_export() {
    use hares_equipment::Equipment;

    let mut dc_pv = dc_pv_config();
    dc_pv.capacity_w = 5_000.0;
    let env = hybrid_env(&dc_pv, 1_000.0, false, None);
    let mut bat = make_hybrid_with_config(
        BatteryConfig {
            backed_buses: None,
            dc_pv: Some(dc_pv),
            inverter_ac_limit_w: Some(5_000.0),
            initial_soc: Some(0.95),
            max_soc: Some(0.95),
            ..base_battery_config()
        },
        &env,
    );
    bat.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1_500.0,
        ramp_rate_w_per_s: None,
    })
    .expect("power limit");

    bat.prepare_site_pv(&env, Duration::from_secs(900))
        .expect("prepare");
    assert!(
        bat.prepared_pv_availability_w().expect("availability") <= 1_500.0 + 1e-9,
        "prepared availability must reflect the active operator PowerLimit"
    );

    let mut ports = PortSlots::default();
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("step");

    let active_w = bat.telemetry().get("active_power_kw").expect("active");
    let dc_avail = bat
        .telemetry()
        .get("dc_available_kw")
        .expect("dc_available");
    let pv_to_load = bat.telemetry().get("pv_to_load_kw").expect("pv_to_load");
    let pv_to_pack = bat
        .telemetry()
        .get("pv_to_battery_dc_kw")
        .expect("pv_to_pack");
    let pv_to_grid = bat.telemetry().get("pv_to_grid_kw").expect("pv_to_grid");
    let clip = bat.telemetry().get("inverter_clipping_kw").expect("clip");
    let curtail = bat.telemetry().get("curtailment_kw").expect("curtailment");

    assert!(
        (active_w + 1_500.0).abs() < 1e-6,
        "PowerLimit must cap integrated PV export at 1500 W, got {active_w} W"
    );
    assert_eq!(
        clip, 0.0,
        "operator curtailment below the 5 kW inverter rating must not book as hardware clipping"
    );
    assert!(
        curtail > 0.0,
        "excess PV blocked by PowerLimit must book to curtailment"
    );
    let harvest_sum = pv_to_load + pv_to_pack + pv_to_grid + clip + curtail;
    assert!(
        (dc_avail - harvest_sum).abs() < 1e-9,
        "harvest conservation violated under PowerLimit: {dc_avail} vs {harvest_sum}"
    );
}

// ---------------------------------------------------------------------------
// Inline bypass UPS
// ---------------------------------------------------------------------------

/// A bypass UPS with the given pass-through rating, efficiency, charge cap,
/// backed scope and initial SOC, ready to step.
fn make_bypass_battery(
    pass_through_limit_w: Option<f64>,
    bypass_efficiency: Option<f64>,
    bypass_charge_limit_w: Option<f64>,
    backed_buses: Option<Vec<BusId>>,
    initial_soc: f64,
) -> Battery {
    let mut cfg = base_battery_config();
    cfg.bypass_mode = true;
    cfg.pass_through_limit_w = pass_through_limit_w;
    cfg.bypass_efficiency = bypass_efficiency;
    cfg.bypass_charge_limit_w = bypass_charge_limit_w;
    cfg.backed_buses = backed_buses;
    cfg.initial_soc = Some(initial_soc);
    let config = EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg)
        .expect("typed bypass config");
    let env = base_env();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass battery");
    bat
}

/// A ports table with `watts` of gross load accumulated on `bus`.
fn ports_with_load(watts: f64, bus: BusId) -> PortSlots {
    let mut ports = PortSlots::default();
    ports
        .accumulate(&PortContribution::Electrical {
            active_power_w: watts,
            reactive_power_var: 0.0,
            bus_id: bus,
            switchover_unserved_w: 0.0,
        })
        .expect("accumulate load");
    ports
}

/// A downstream load above the declared pass-through rating fails closed with
/// the typed invariant error naming the UPS, the actual load and the limit,
/// and leaves SOC untouched because the check runs before any commit.
#[test]
fn bypass_pass_through_limit_fails_closed_before_soc_mutation() {
    let mut bat = make_bypass_battery(Some(1000.0), Some(1.0), Some(1000.0), None, 0.5);
    let env = base_env();
    let soc_before = bat.telemetry().get("soc").expect("soc");
    let mut ports = ports_with_load(1500.0, BusId::MAIN);

    let err = bat
        .step(&env, Duration::from_secs(60), &mut ports)
        .expect_err("a pass-through overload must fail closed");
    match err {
        HaresError::InvariantViolation {
            check_name,
            value,
            tolerance,
        } => {
            assert!(check_name.contains("pass_through_limit"), "{check_name}");
            assert!(check_name.contains("InlineUps"), "{check_name}");
            assert!((value - 1500.0).abs() < 1e-9, "actual {value}");
            assert!((tolerance - 1000.0).abs() < 1e-9, "limit {tolerance}");
        }
        other => panic!("expected InvariantViolation, got {other:?}"),
    }
    assert_eq!(
        bat.telemetry().get("soc"),
        Some(soc_before),
        "a pass-through breach must not mutate SOC"
    );
}

/// A downstream load exactly at the limit, with extra input-side standby
/// and bypass losses, does not falsely trip: the check is on the adjusted
/// gross downstream load excluding the UPS's own losses.
#[test]
fn bypass_load_at_the_limit_with_input_losses_does_not_falsely_trip() {
    let mut cfg = base_battery_config();
    cfg.bypass_mode = true;
    cfg.pass_through_limit_w = Some(1000.0);
    cfg.bypass_efficiency = Some(0.9);
    cfg.bypass_charge_limit_w = Some(0.0);
    cfg.standby_power_w = Some(50.0);
    cfg.initial_soc = Some(0.5);
    let config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    let env = base_env();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass battery");
    let mut ports = ports_with_load(1000.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("a load at the limit must not trip");
    let expected_input_w = 50.0 + 1000.0 * (1.0 / 0.9 - 1.0);
    let actual_input_w = bat.telemetry().get("active_power_kw").unwrap();
    assert!(
        (actual_input_w - expected_input_w).abs() < 1e-6,
        "input-side losses must book without entering the rating check: {actual_input_w} W"
    );
}

/// A bypass UPS declared without `bypass_efficiency` models an ideal switch
/// and raises a structured init warning naming the missing field.
#[test]
fn bypass_ideal_switch_emits_a_structured_init_warning() {
    let mut bat = make_bypass_battery(None, None, None, None, 0.5);
    let mut warnings = Vec::new();
    bat.drain_warnings(&mut warnings);
    assert!(
        warnings
            .iter()
            .any(|w| w.message.contains("bypass_efficiency")),
        "the ideal-switch model must warn naming bypass_efficiency: {warnings:?}"
    );
}

/// A declared bypass efficiency books the raw input-side loss on the input
/// bus: `D_pos * (1 / eta - 1)`.
#[test]
fn bypass_efficiency_books_input_side_loss() {
    let mut bat = make_bypass_battery(Some(5000.0), Some(0.9), Some(0.0), None, 0.5);
    let env = base_env();
    let mut ports = ports_with_load(900.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step");
    let active_w = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active power");
    let expected_w = 900.0 * (1.0 / 0.9 - 1.0);
    assert!(
        (active_w - expected_w).abs() < 1e-6,
        "the input-side loss must be {expected_w} W, got {active_w} W"
    );
}

/// `bypass_charge_limit_w` honors `Some(0.0)` (no utility AC recharge) and
/// `Some(w)` (a capped recharge), with `None` recharging to `max_charge_w`.
#[test]
fn bypass_charge_limit_honors_zero_cap_and_none() {
    let env = base_env();

    // Zero disables utility AC recharge.
    let mut bat = make_bypass_battery(Some(5000.0), Some(1.0), Some(0.0), None, 0.5);
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step");
    assert!(
        bat.telemetry().get("active_power_kw").unwrap_or(-1.0).abs() < 1e-9,
        "Some(0.0) must disable utility AC recharge, got {:?}",
        bat.telemetry().get("active_power_kw")
    );

    // A cap bounds the recharge.
    let mut bat = make_bypass_battery(Some(5000.0), Some(1.0), Some(2000.0), None, 0.5);
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step");
    let capped_w = bat.telemetry().get("active_power_kw").unwrap_or(0.0);
    assert!(
        (capped_w - 2000.0).abs() < 1.0,
        "Some(2000.0) must cap the recharge at 2 kW, got {capped_w} W"
    );

    // None recharges up to max_charge_w.
    let mut bat = make_bypass_battery(Some(5000.0), Some(1.0), None, None, 0.5);
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step");
    let uncapped_w = bat.telemetry().get("active_power_kw").unwrap_or(0.0);
    assert!(
        uncapped_w > capped_w,
        "None must recharge beyond the 2 kW cap, got {uncapped_w} W"
    );
}

/// A runtime discharge command cannot be served while the input is live: the
/// step fails closed with a typed control error.
#[test]
fn bypass_rejects_a_runtime_discharge_command() {
    let mut bat = make_bypass_battery(Some(5000.0), Some(1.0), Some(0.0), None, 0.5);
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -1000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply discharge setpoint");
    let env = base_env();
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    let err = bat
        .step(&env, Duration::from_secs(60), &mut ports)
        .expect_err("a discharge command in bypass must fail closed");
    assert!(
        err.to_string().contains("bypass"),
        "the error must name the bypass constraint, got: {err}"
    );

    bat.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.4,
        min_soc: Some(0.15),
        max_soc: Some(0.95),
    })
    .expect("apply a lower SOC target");
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    let err = bat
        .step(&env, Duration::from_secs(60), &mut ports)
        .expect_err("a lower SOC target is also a discharge command");
    assert!(
        err.to_string().contains("bypass"),
        "the SOC-target rejection must name the bypass constraint, got: {err}"
    );
}

/// While bypass is active, a non-negative `PowerSetpoint` caps AC recharge
/// power below `bypass_charge_limit_w` (and `0.0 W` pauses recharge).
#[test]
fn bypass_manual_power_setpoint_caps_and_pauses_ac_recharge() {
    let mut bat = make_bypass_battery(Some(5000.0), Some(1.0), Some(3000.0), None, 0.5);
    let env = base_env();

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 100.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply positive charge setpoint");
    let soc_start = bat.telemetry().get("soc").expect("initial soc");
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step with 100 W cap");
    assert_eq!(bat.telemetry().get("bypass_active"), Some(1.0));
    let capped_w = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active power");
    assert!(
        (capped_w - 100.0).abs() < 1e-3,
        "PowerSetpoint(100 W) must cap bypass recharge at 100 W, got {capped_w} W"
    );
    let soc_after_100 = bat.telemetry().get("soc").expect("soc after 100 W");
    assert!(
        soc_after_100 > soc_start,
        "100 W bypass recharge must raise SOC"
    );

    // Zero setpoint pauses bypass recharge completely.
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply zero setpoint");
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step with 0 W cap");
    assert_eq!(bat.telemetry().get("bypass_active"), Some(1.0));
    let paused_w = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active power");
    assert!(
        paused_w.abs() < 1e-9,
        "PowerSetpoint(0 W) must yield 0 W bypass recharge, got {paused_w} W"
    );
    assert_eq!(
        bat.telemetry().get("soc"),
        Some(soc_after_100),
        "PowerSetpoint(0 W) must leave SOC unchanged"
    );
}

/// While bypass is active, a charge-direction `SOCTarget` acts as the
/// effective SOC ceiling so recharge stops at `target_soc` instead of
/// continuing to `soc_target_max`.
#[test]
fn bypass_manual_soc_target_stops_ac_recharge_at_target() {
    let mut bat = make_bypass_battery(Some(5000.0), Some(1.0), Some(3000.0), None, 0.5);
    let env = base_env();

    bat.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.52,
        min_soc: Some(0.15),
        max_soc: Some(0.95),
    })
    .expect("apply charge-direction SOCTarget");

    // One hour at 3000 W would move SOC far past 0.52 on a 10 kWh pack;
    // recharge must stop cleanly at 0.52.
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(3600), &mut ports)
        .expect("bypass step charging to target");
    let soc_after = bat.telemetry().get("soc").expect("soc after charge");
    assert!(
        (soc_after - 0.52).abs() < 1e-9,
        "bypass recharge must stop at target_soc 0.52, got {soc_after}"
    );

    // On a subsequent step at target, recharge stays at 0 W.
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(3600), &mut ports)
        .expect("bypass step holding at target");
    let hold_w = bat
        .telemetry()
        .get("active_power_kw")
        .expect("active power");
    assert!(
        hold_w.abs() < 1e-9,
        "bypass recharge must idle once target_soc is reached, got {hold_w} W"
    );
    assert!(
        (bat.telemetry().get("soc").expect("soc") - 0.52).abs() < 1e-9,
        "SOC must remain at 0.52"
    );
}

/// Grid-code frequency response may curtail bypass recharge, but it must not
/// turn the pass-through unit into a source while its AC input is live.
#[test]
fn bypass_under_frequency_response_cannot_discharge_the_pack() {
    use hares_equipment::{Der1547Category, Der1547Settings};

    let mut cfg = base_battery_config();
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(1.0);
    cfg.bypass_charge_limit_w = Some(1000.0);
    cfg.der_1547 = Some(Der1547Settings {
        category: Some(Der1547Category::CatII),
        grid_code: None,
        overrides: None,
        volt_var: None,
        volt_watt: None,
        priority: None,
    });
    let config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    let mut env = base_env();
    env.grid.frequency_hz = 59.0;
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass battery");
    let mut ports = ports_with_load(500.0, BusId::MAIN);

    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step");

    let active_w = bat.telemetry().get("active_power_kw").unwrap();
    assert!(
        active_w >= 0.0,
        "frequency response must not discharge a live-input bypass UPS, got {active_w} W"
    );
    let adjustment_pu = bat.telemetry().get("der1547_fw_adj_pu").unwrap();
    assert!(
        (adjustment_pu - 0.2).abs() < 1e-12,
        "telemetry must report the delivered 1000 W curtailment on a 5000 W rating, got {adjustment_pu} pu"
    );
}

/// Over-frequency absorption remains bounded by the configured bypass
/// recharge cap rather than the pack's larger charge rating.
#[test]
fn bypass_over_frequency_response_respects_the_recharge_cap() {
    use hares_equipment::{Der1547Category, Der1547Settings};

    let mut cfg = base_battery_config();
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(1.0);
    cfg.bypass_charge_limit_w = Some(1000.0);
    cfg.der_1547 = Some(Der1547Settings {
        category: Some(Der1547Category::CatII),
        grid_code: None,
        overrides: None,
        volt_var: None,
        volt_watt: None,
        priority: None,
    });
    let config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    let mut env = base_env();
    env.grid.frequency_hz = 61.0;
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass battery");
    let mut ports = ports_with_load(500.0, BusId::MAIN);

    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("bypass step");

    let active_w = bat.telemetry().get("active_power_kw").unwrap();
    assert!(
        active_w <= 1000.0 + 1e-6,
        "frequency response exceeded the 1000 W bypass recharge cap: {active_w} W"
    );
}

/// A hybrid bypass UPS recharges from DC solar first and tops up with AC,
/// with zero AC backfeed; `Some(0.0)` reduces the AC leg to zero while solar
/// still charges, proving AC is reduced before solar.
#[test]
fn hybrid_bypass_recharges_from_solar_before_ac_with_zero_backfeed() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 800.0, false, None);

    let mut config = base_battery_config();
    config.bypass_mode = true;
    config.bypass_efficiency = Some(1.0);
    config.bypass_charge_limit_w = Some(1000.0);
    config.dc_pv = Some(dc_pv.clone());
    config.inverter_ac_limit_w = Some(5000.0);
    config.standby_power_w = Some(0.0);
    let mut bat = make_hybrid_with_config(config, &env);
    let mut ports = ports_with_load(700.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid bypass step");
    assert_eq!(bat.telemetry().get("bypass_active"), Some(1.0));
    assert!(
        (bat.telemetry().get("pass_through_power_kw").unwrap() - 700.0).abs() < 1e-6,
        "the pass-through channel carries the downstream load"
    );
    assert!(
        bat.telemetry().get("pv_to_battery_dc_kw").unwrap() > 0.0,
        "DC solar charges the pack first"
    );
    assert!(
        bat.telemetry().get("grid_to_battery_kw").unwrap() > 0.0,
        "AC tops up the recharge"
    );
    assert_eq!(
        bat.telemetry().get("pv_to_grid_kw"),
        Some(0.0),
        "the bypass UPS never backfeeds PV to the AC bus"
    );
    assert_eq!(bat.telemetry().get("battery_to_grid_kw"), Some(0.0));

    // Zero AC cap: the AC leg is reduced to zero while solar still charges.
    let mut config = base_battery_config();
    config.bypass_mode = true;
    config.bypass_efficiency = Some(1.0);
    config.bypass_charge_limit_w = Some(0.0);
    config.dc_pv = Some(dc_pv);
    config.inverter_ac_limit_w = Some(5000.0);
    config.standby_power_w = Some(0.0);
    let mut bat = make_hybrid_with_config(config, &env);
    let mut ports = ports_with_load(700.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid bypass step");
    assert_eq!(
        bat.telemetry().get("grid_to_battery_kw"),
        Some(0.0),
        "a zero AC cap reduces the AC recharge before solar"
    );
    assert!(
        bat.telemetry().get("pv_to_battery_dc_kw").unwrap() > 0.0,
        "solar still charges with the AC leg disabled"
    );
}

/// On a hybrid bypass UPS, a manual non-negative `PowerSetpoint` caps bypass
/// recharge power (including `0.0 W` pausing both AC and DC solar recharge).
#[test]
fn hybrid_bypass_manual_power_setpoint_caps_and_pauses_recharge() {
    let dc_pv = dc_pv_config();
    let dark_env = hybrid_env(&dc_pv, 0.0, false, None);

    let mut config = base_battery_config();
    config.bypass_mode = true;
    config.bypass_efficiency = Some(1.0);
    config.bypass_charge_limit_w = Some(3000.0);
    config.dc_pv = Some(dc_pv.clone());
    config.inverter_ac_limit_w = Some(5000.0);
    config.standby_power_w = Some(0.0);
    config.initial_soc = Some(0.5);
    let mut bat = make_hybrid_with_config(config, &dark_env);

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 100.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply 100 W setpoint");
    let soc_start = bat.telemetry().get("soc").expect("soc");
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&dark_env, Duration::from_secs(60), &mut ports)
        .expect("hybrid bypass step with 100 W cap");
    assert_eq!(bat.telemetry().get("bypass_active"), Some(1.0));
    let grid_w = bat
        .telemetry()
        .get("grid_to_battery_kw")
        .expect("grid_to_battery");
    assert!(
        (grid_w - 100.0).abs() < 1e-3,
        "PowerSetpoint(100 W) must cap hybrid bypass AC recharge at 100 W, got {grid_w} W"
    );
    let soc_after_100 = bat.telemetry().get("soc").expect("soc");
    assert!(soc_after_100 > soc_start);

    // Zero setpoint pauses recharge even when DC solar irradiance is available.
    let sunny_env = hybrid_env(&dc_pv, 800.0, false, None);
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("apply 0 W setpoint");
    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&sunny_env, Duration::from_secs(60), &mut ports)
        .expect("hybrid bypass step with 0 W cap");
    assert_eq!(bat.telemetry().get("grid_to_battery_kw"), Some(0.0));
    assert_eq!(bat.telemetry().get("pv_to_battery_dc_kw"), Some(0.0));
    assert_eq!(
        bat.telemetry().get("soc"),
        Some(soc_after_100),
        "PowerSetpoint(0 W) must leave hybrid SOC unchanged"
    );
}

/// On a hybrid bypass UPS, a charge-direction `SOCTarget` sets the effective
/// SOC ceiling so combined DC solar and AC recharge stops at `target_soc`.
#[test]
fn hybrid_bypass_manual_soc_target_stops_recharge_at_target() {
    let dc_pv = dc_pv_config();
    let sunny_env = hybrid_env(&dc_pv, 800.0, false, None);

    let mut config = base_battery_config();
    config.bypass_mode = true;
    config.bypass_efficiency = Some(1.0);
    config.bypass_charge_limit_w = Some(3000.0);
    config.dc_pv = Some(dc_pv);
    config.inverter_ac_limit_w = Some(5000.0);
    config.standby_power_w = Some(0.0);
    config.initial_soc = Some(0.5);
    let mut bat = make_hybrid_with_config(config, &sunny_env);

    bat.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.52,
        min_soc: Some(0.15),
        max_soc: Some(0.95),
    })
    .expect("apply charge-direction SOCTarget");

    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&sunny_env, Duration::from_secs(3600), &mut ports)
        .expect("hybrid bypass step charging to target");
    let soc_after = bat.telemetry().get("soc").expect("soc after charge");
    assert!(
        (soc_after - 0.52).abs() < 1e-9,
        "hybrid bypass recharge must stop at target_soc 0.52, got {soc_after}"
    );

    let mut ports = ports_with_load(500.0, BusId::MAIN);
    bat.step(&sunny_env, Duration::from_secs(3600), &mut ports)
        .expect("hybrid bypass step holding at target");
    assert_eq!(bat.telemetry().get("grid_to_battery_kw"), Some(0.0));
    assert_eq!(bat.telemetry().get("pv_to_battery_dc_kw"), Some(0.0));
    assert!(
        (bat.telemetry().get("soc").expect("soc") - 0.52).abs() < 1e-9,
        "hybrid SOC must remain at 0.52"
    );
}

/// A live upstream island supplies the AC portion of hybrid bypass recharge
/// in the same step: the pre-source component net is not the limit, and the
/// measured surplus covers input-side losses before pack recharge.
#[test]
fn hybrid_bypass_recharges_from_a_live_upstream_island() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, true, Some(1.0));
    let mut config = base_battery_config();
    config.bypass_mode = true;
    config.bypass_efficiency = Some(0.9);
    config.bypass_charge_limit_w = Some(1000.0);
    config.backed_buses = Some(vec![BusId(1)]);
    config.dc_pv = Some(dc_pv);
    config.inverter_ac_limit_w = Some(5000.0);
    config.standby_power_w = Some(50.0);
    config.initial_soc = Some(0.4);

    // The coordinated component net also carries 1300 W of input-bus load.
    // Only the 700 W backed load below enters the pass-through power meter.
    let run = |config: BatteryConfig, surplus_w: Option<f64>| {
        let mut bat = make_hybrid_with_config(config, &env);
        bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
            local_net_w: Some(2000.0),
            upstream_island_surplus_w: surplus_w,
            ..Default::default()
        })
        .expect("allowances");
        let mut ports = PortSlots::from_declarations(bat.ports());
        ports
            .accumulate(&PortContribution::Electrical {
                active_power_w: 700.0,
                reactive_power_var: 0.0,
                bus_id: BusId(1),
                switchover_unserved_w: 0.0,
            })
            .expect("downstream load");
        bat.step(&env, Duration::from_secs(900), &mut ports)
            .expect("hybrid bypass step");
        bat.telemetry().get("grid_to_battery_kw").unwrap()
    };

    let uncapped_w = run(config.clone(), None);
    assert!(
        (uncapped_w - 1000.0).abs() < 1e-6,
        "the upstream island must supply the capped AC recharge, got {uncapped_w} W"
    );

    let bounded_w = run(config, Some(400.0));
    let expected_w = 400.0 - 50.0 - 700.0 * (1.0 / 0.9 - 1.0);
    assert!(
        (bounded_w - expected_w).abs() < 1e-6,
        "standby and bypass loss must consume upstream headroom first: \
         expected {expected_w} W, got {bounded_w} W"
    );
}

/// A hybrid bypass UPS with its input dead islands its backed sub-bus on
/// stored energy and runs the DC-bus ladder.
#[test]
fn hybrid_bypass_islands_its_backed_bus_through_the_dc_ladder() {
    let dc_pv = dc_pv_config();
    let mut env = hybrid_env(&dc_pv, 100.0, true, None);
    // The input (MAIN) is dead; the backed bus 1 is islanded at nominal.
    env.grid.sub_buses = vec![hares_types::SubBusGridState::islanded(BusId(1), 1.0)];
    let mut config = base_battery_config();
    config.bypass_mode = true;
    config.bypass_efficiency = Some(1.0);
    config.backed_buses = Some(vec![BusId(1)]);
    config.dc_pv = Some(dc_pv);
    config.inverter_ac_limit_w = Some(5000.0);
    config.standby_power_w = Some(0.0);
    config.initial_soc = Some(0.6);
    let mut bat = make_hybrid_with_config(config, &env);
    // The coordinator supplies the backed component's net.
    bat.set_site_export_allowances(hares_equipment::EquipmentSiteExportAllowances {
        local_net_w: Some(2000.0),
        ..Default::default()
    })
    .expect("allowances");
    let mut ports = PortSlots::from_declarations(bat.ports());
    bat.step(&env, Duration::from_secs(900), &mut ports)
        .expect("hybrid island step");
    assert_eq!(bat.telemetry().get("bypass_active"), Some(0.0));
    assert!(
        bat.telemetry().get("pv_to_load_kw").unwrap() > 0.0,
        "the ladder serves the load from PV"
    );
    assert!(
        bat.telemetry().get("battery_to_load_kw").unwrap() > 0.0,
        "the ladder serves the residual load from the pack"
    );
}

/// A non-bypass battery never registers the inline bypass channels, so a
/// legacy battery's telemetry surface is unchanged.
#[test]
fn non_bypass_battery_does_not_register_bypass_telemetry() {
    let mut bat = make_battery();
    let env = base_env();
    step_n(&mut bat, 1, &env);
    assert_eq!(bat.telemetry().get("bypass_active"), None);
    assert_eq!(bat.telemetry().get("pass_through_power_kw"), None);
}

/// A single-bus bypass UPS (no explicit scope) backs its own input bus, so
/// during an outage it islands that bus on stored energy instead of treating
/// its own island as a live input and idling.
#[test]
fn single_bus_bypass_ups_islands_on_stored_energy() {
    let mut bat = make_bypass_battery(Some(5000.0), Some(1.0), Some(0.0), None, 0.6);
    let mut env = base_env();
    env.grid.voltage_pu = 0.0;
    env.grid.island_bus_voltage_pu = Some(1.0);
    let mut ports = ports_with_load(800.0, BusId::MAIN);
    bat.step(&env, Duration::from_secs(60), &mut ports)
        .expect("island step");
    assert_eq!(
        bat.telemetry().get("bypass_active"),
        Some(0.0),
        "a UPS holding its own bus up is islanding, not passing through"
    );
    assert!(
        bat.telemetry().get("active_power_kw").unwrap() < 0.0,
        "the pack discharges to serve the island, got {:?}",
        bat.telemetry().get("active_power_kw")
    );
}

/// A bypass UPS actively passing through its live input bus delivers no
/// pack discharge, so it must not be counted as an upstream island source;
/// once its input is dead it islands on stored energy and reports its
/// capability.
#[test]
fn available_island_discharge_is_none_while_bypassing_and_some_on_input_loss() {
    let bat = make_bypass_battery(
        Some(5000.0),
        Some(1.0),
        Some(0.0),
        Some(vec![BusId(1)]),
        0.6,
    );

    // Utility up: MAIN is live, the UPS passes through, no pack discharge.
    let pass_through_env = base_env();
    assert_eq!(
        bat.available_island_discharge_w(&pass_through_env, Duration::from_secs(60)),
        None,
        "a bypass UPS passing through a live input must contribute no island discharge"
    );

    // Utility out and MAIN dead: the UPS opens its switch and islands BusId(1).
    let mut island_env = base_env();
    island_env.grid.voltage_pu = 0.0;
    island_env.grid.island_bus_voltage_pu = None;
    island_env.grid.main_energized_fraction = 0.0;
    assert_eq!(
        bat.available_island_discharge_w(&island_env, Duration::from_secs(60)),
        Some(5000.0),
        "an islanding bypass UPS must still report its discharge capability"
    );
}

/// A hybrid source's advertised delivery also respects its pack's electrical
/// ceiling, independently of its shared-inverter and nameplate ratings.
#[test]
fn available_island_discharge_reflects_hybrid_pack_electrical_limit() {
    let dc_pv = dc_pv_config();
    let env = hybrid_env(&dc_pv, 0.0, true, Some(1.0));
    let mut config = base_battery_config();
    config.initial_soc = Some(0.9);
    config.n_series = Some(96);
    config.n_parallel = Some(1);
    config.cell_resistance_ohm = Some(0.2);
    config.dc_pv = Some(dc_pv);
    config.inverter_ac_limit_w = Some(5000.0);
    let bat = make_hybrid_with_config(config, &env);

    let available = bat
        .available_island_discharge_w(&env, Duration::from_secs(60))
        .expect("a charged hybrid is an island source");
    let cell_ocv = hares_equipment::OcvTable::default_li_nmc().voltage_at_soc(0.9);
    let pack_ocv = 96.0 * cell_ocv;
    let expected = pack_ocv.powi(2) / (4.0 * 96.0 * 0.2) * 0.97;
    assert!(
        (available - expected).abs() < 1e-9,
        "expected the matched-impedance AC bound {expected} W, got {available} W"
    );
}

/// A partial transfer scales the resistive pack's instantaneous
/// matched-impedance ceiling into the same step-average bound on both the
/// AC-coupled and shared-inverter dispatch paths.
#[test]
fn immediate_transfer_scales_pack_matched_impedance_on_ac_and_hybrid_paths() {
    for hybrid in [false, true] {
        let mut config = base_battery_config();
        config.initial_soc = Some(0.9);
        config.n_series = Some(96);
        config.n_parallel = Some(1);
        config.cell_resistance_ohm = Some(0.2);
        config.island_transfer = IslandTransfer::immediate(30_000.0).expect("valid transfer");
        let dc_pv = dc_pv_config();
        if hybrid {
            config.dc_pv = Some(dc_pv.clone());
            config.inverter_ac_limit_w = Some(5000.0);
        }
        let equipment =
            EquipmentConfig::from_typed("Battery".to_string(), "Battery".to_string(), config)
                .expect("battery config");
        let mut env = if hybrid {
            hybrid_env(&dc_pv, 0.0, true, Some(1.0))
        } else {
            base_env()
        };
        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = Some(1.0);
        env.grid.main_energized_fraction = 0.5;
        let mut bat = Battery::new(equipment.clone());
        bat.init(&equipment, &env).expect("battery init");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("discharge command");
        let mut ports = if hybrid {
            ports_with_load(4000.0, BusId::MAIN)
        } else {
            PortSlots::default()
        };

        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("transfer step");

        let cell_ocv = hares_equipment::OcvTable::default_li_nmc().voltage_at_soc(0.9);
        let pack_ocv = 96.0 * cell_ocv;
        let full_step_ac_limit = pack_ocv.powi(2) / (4.0 * 96.0 * 0.2) * 0.97;
        let expected = full_step_ac_limit * 0.5;
        let delivered = -ports.electrical.generation_power_w;
        assert!(
            (delivered - expected).abs() < 1e-9,
            "hybrid={hybrid}: the half-step pack ceiling is {expected} W, got {delivered} W"
        );
    }
}

/// The upstream capability a downstream bypass UPS sees is the source's
/// deliverable discharge: its nameplate limit when stored energy is ample,
/// and its stored-energy headroom when that binds first.
#[test]
fn available_island_discharge_reflects_nameplate_and_soc_headroom() {
    let env = base_env();

    let mut ample = base_battery_config();
    ample.initial_soc = Some(0.5);
    let config = EquipmentConfig::from_typed("Source".to_string(), "Battery".to_string(), ample)
        .expect("typed config");
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    assert_eq!(
        bat.available_island_discharge_w(&env, Duration::from_secs(60)),
        Some(5000.0),
        "ample stored energy reports the nameplate discharge limit"
    );

    let mut shallow = base_battery_config();
    shallow.initial_soc = Some(0.151);
    let config = EquipmentConfig::from_typed("Source".to_string(), "Battery".to_string(), shallow)
        .expect("typed config");
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init");
    let available = bat
        .available_island_discharge_w(&env, Duration::from_secs(60))
        .expect("an island source reports its capability");
    let expected = (0.151 - 0.15) * 13.5 * 3.6e6 / 60.0 * 0.97;
    assert!(
        (available - expected).abs() < 1e-9,
        "expected the stored-energy bound {expected} W, got {available} W"
    );
}
