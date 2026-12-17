use super::*;

// ── Telemetry tests ───────────────────────────────────────────────

#[test]
fn telemetry_home_plugged_in() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert!(ev.telemetry().get("active_power_kw").unwrap() > 0.0);
    assert_eq!(ev.telemetry().get("away_charge_power_kw"), Some(0.0));
    assert_eq!(ev.telemetry().get("connection_state"), Some(0.0));
}

#[test]
fn telemetry_away_plugged_in() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 11500.0 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(ev.telemetry().get("active_power_kw"), Some(0.0));
    // away_charge_power_w is the actual intake after CC-CV taper, not the
    // external charger's rated power. At SOC=0.3 the actual power is limited
    // by the EV's internal charging rate.
    let away_w = ev.telemetry().get("away_charge_power_kw").unwrap();
    assert!(away_w > 0.0, "should be charging away");
    assert_eq!(ev.telemetry().get("connection_state"), Some(1.0));
}

#[test]
fn telemetry_disconnected() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(ev.telemetry().get("active_power_kw"), Some(0.0));
    assert_eq!(ev.telemetry().get("away_charge_power_kw"), Some(0.0));
    assert_eq!(
        ev.telemetry().get("connection_state"),
        Some(TELEMETRY_STATE_DISCONNECTED)
    );
}

#[test]
fn telemetry_has_capacity_and_fuel_economy() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // CAPACITY_KWH reports the usable capacity (rated × SOH × the
    // temperature derate at the ambient-resolved pack temperature).
    assert!(
        (ev.telemetry().get("capacity_kwh").unwrap() - 60.0 * 3.6e6 * capacity_derate_at(10.0))
            .abs()
            < 1e-3
    );
    // The telemetry value is the SI fuel economy's own round trip (the
    // config enters J/m; the working value converts back): the pair's
    // last-bit move is the unit move's recorded movement, so the
    // assertion is on the value within its ulp.
    assert!((ev.telemetry().get("fuel_economy_kwh_per_mi").unwrap() - 0.325).abs() < 1e-12,);
}

// ── Away charging physics parity tests ────────────────────────────

#[test]
fn away_charge_zero_power_idles() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 0.0 })
        .unwrap();

    let soc_before = ev.soc;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    assert_eq!(
        ev.soc, soc_before,
        "zero away charge power should not change SOC"
    );
}

#[test]
fn ev_defaults_to_home_plugged_in() {
    let config = ev_config(base_raw());
    let ev = Ev::new(config);
    assert_eq!(ev.connection_state, EvConnectionState::HomePluggedIn);
}

#[test]
fn ev_control_capabilities_include_new_signals() {
    let config = ev_config(base_raw());
    let ev = Ev::new(config);
    let caps = ev.descriptor().control_capabilities;
    assert!(caps.contains(ControlCapabilities::EV_PLUG_IN));
    assert!(caps.contains(ControlCapabilities::EV_DRIVE));
    assert!(caps.contains(ControlCapabilities::EV_AWAY_CHARGE));
    assert!(caps.contains(ControlCapabilities::EV_SET_READY_BY));
    assert!(caps.contains(ControlCapabilities::DEMAND_RESPONSE));
}

#[test]
fn ev_charging_strategy_v2g_from_config() {
    let mut raw = base_raw();
    let json = serde_json::to_string(&hares_types::ChargingStrategy::V2G {
        min_soc: 0.3,
        max_export_w: 7200.0,
        price_threshold: 0.25,
    })
    .unwrap();
    raw.insert(
        KEY_CHARGING_STRATEGY.to_string(),
        crate::config::ConfigValue::Text(json),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(
        ev.charging_strategy(),
        &hares_types::ChargingStrategy::V2G {
            min_soc: 0.3,
            max_export_w: 7200.0,
            price_threshold: 0.25,
        }
    );
}

#[test]
fn ev_charging_strategy_backward_compat() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(
        ev.charging_strategy(),
        &hares_types::ChargingStrategy::Immediate { target_soc: 1.0 }
    );
}

#[test]
fn actor_seed_nightly_returns_ev_seed() {
    let mut raw = base_raw();
    let json = serde_json::to_string(&hares_types::ChargingStrategy::Nightly {
        off_peak_start_hour: 23.0,
        off_peak_end_hour: 6.0,
        target_soc: 0.9,
    })
    .unwrap();
    raw.insert(
        KEY_CHARGING_STRATEGY.to_string(),
        crate::config::ConfigValue::Text(json),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    let seed = ev.actor_seed();
    assert!(seed.is_some());
    match seed.unwrap() {
        crate::ActorSeed::Ev {
            strategy,
            plug_in_policy,
            capacity_j,
            max_charge_w,
            ..
        } => {
            assert!(matches!(
                strategy,
                hares_types::ChargingStrategy::Nightly { .. }
            ));
            assert_eq!(plug_in_policy, hares_types::PlugInPolicy::Always);
            // The seed carries the degradation-adjusted rating (rated × SOH,
            // temperature-independent) -- never the live usable capacity, so
            // the driver's belief model does not freeze the init-time
            // ambient into the whole run. Fresh pack: SOH 1.0 → exactly the
            // 60 kWh rating, at any init temperature.
            assert!(
                (capacity_j - 60.0 * 3.6e6).abs() < 1e-3,
                "the seed capacity must be the degradation-adjusted rating \
                 (temperature-independent), got {capacity_j} J"
            );
            assert!((max_charge_w - 7200.0).abs() < 1e-6);
        }
        _ => panic!("expected Ev seed"),
    }
}

// ── Physics-grounded EV driver lifecycle tests ────────────────────

/// Physics reference: L2 7.2 kW charger, 90% efficiency, 60 kWh battery.
/// DC energy per hour = 7.2 * 0.90 = 6.48 kWh/h
/// SOC increase per hour = 6.48 / 60 = 0.108
/// After 4 h from SOC 0.50: SOC = 0.50 + 4*0.108 = 0.932
///
/// Validates DC = AC * eta (not AC = DC * eta which would overstate by 11%).
#[test]
fn l2_charging_energy_accounting() {
    let mut raw = base_raw();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    for _ in 0..240 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    }

    // 4 h × 7.2 kW × η 0.9 of DC energy over the usable capacity (rated ×
    // the temperature derate at the unpinned 10 °C ambient, constant via
    // UA = 0), from SOC 0.5.
    let expected_soc = 0.5 + (7.2 * 0.9 * 4.0) / (60.0 * capacity_derate_at(10.0));
    assert!(
        (ev.soc - expected_soc).abs() < 0.005,
        "After 4h L2 charging: expected SOC ~ {expected_soc}, got {}",
        ev.soc
    );
}

/// Same setup as above; charge until full.
/// DC energy needed = 0.50 * 60 = 30.0 kWh
/// Time = 30.0 / (7.2 * 0.90) = 4.630 h ~ 278 minutes
#[test]
fn charging_reaches_full_at_correct_time() {
    let mut raw = base_raw();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut full_step = None;
    for step in 1..=400 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
        if ev.soc >= 1.0 - 1e-9 && full_step.is_none() {
            full_step = Some(step);
        }
    }

    let step: i32 = full_step.expect("EV should reach full within 400 minutes");
    // DC energy needed = 0.5 × usable capacity (rated × the temperature
    // derate at the unpinned 10 °C ambient, held constant by UA = 0);
    // time = energy / (7.2 × 0.9).
    let usable_j = 60.0 * capacity_derate_at(10.0);
    let expected_steps = (0.5 * usable_j / (7.2 * 0.9) * 60.0).ceil() as i32;
    assert!(
        (step - expected_steps).abs() <= 2,
        "Expected full at step ~{expected_steps}, got {step}"
    );
}

/// OCHRE EV_FUEL_ECONOMY default = 0.325 kWh/mile.
/// 30-mile trip: 30 × 0.325 = 9.75 kWh = 3.51e7 J.
/// SOC drop = 3.51e7 / (60 × 3.6e6) = 0.1625
///
/// Validates driving uses fuel economy directly, no charging efficiency applied.
#[test]
fn driving_soc_decrease_matches_fuel_economy() {
    let mut raw = base_raw();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 1.0.into());
    // 0.325 kWh/mi as J/m (the SI raw key, converted once here).
    raw.insert(
        KEY_FUEL_ECONOMY_J_PER_M.to_string(),
        (0.325 * 3.6e6 / 1_609.344).into(),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    let miles = 30.0;
    // 30 mi × 0.325 kWh/mi, in J.
    let drive_j = miles * 0.325 * 3.6e6;
    ev.apply_control_unchecked(&ControlSignal::EvDrive { energy_j: drive_j })
        .unwrap();

    // SOC drop = drive energy / usable capacity (rated × the temperature
    // derate at the unpinned 10 °C ambient initialization).
    let expected_drop = drive_j / (60.0 * 3.6e6 * capacity_derate_at(10.0));
    let actual_drop = 1.0 - ev.soc;
    assert!(
        (actual_drop - expected_drop).abs() < 0.005,
        "Expected SOC drop ~ {expected_drop}, got {actual_drop}"
    );
}

/// Newton's law of cooling: T(t) = T_amb + (T0 - T_amb) * exp(-t/tau)
/// tau = thermal_mass / UA = 20000 / 4.0 = 5000 s
/// T0 = 25 C, T_amb = 10 C
/// After 1 h (3600 s): T = 10 + 15*exp(-3600/5000) = 17.30 C
/// After 2 h (7200 s): T = 10 + 15*exp(-7200/5000) = 13.55 C
#[test]
fn battery_thermal_exponential_decay() {
    let mut raw = base_raw();
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 25.0.into());
    raw.insert(KEY_THERMAL_MASS_J_PER_K.to_string(), 20_000.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 4.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 10.0;
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    // Step 60 minutes (1 h)
    for _ in 0..60 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    }
    let tau = 5000.0_f64;
    let expected_1h = 10.0 + 15.0 * (-3600.0 / tau).exp();
    assert!(
        (ev.battery_temp_c - expected_1h).abs() < 0.1,
        "After 1h: expected {expected_1h:.2} C, got {:.2} C",
        ev.battery_temp_c
    );

    // Step another 60 minutes (total 2 h)
    for _ in 0..60 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    }
    let expected_2h = 10.0 + 15.0 * (-7200.0 / tau).exp();
    assert!(
        (ev.battery_temp_c - expected_2h).abs() < 0.1,
        "After 2h: expected {expected_2h:.2} C, got {:.2} C",
        ev.battery_temp_c
    );
}

/// SOC must clamp: never exceed 1.0 when overcharging, never go below 0.0.
#[test]
fn soc_clamps_at_boundaries() {
    // Charge well past full from SOC 0.5 for 600 minutes
    let mut raw = base_raw();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    for _ in 0..600 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
        assert!(ev.soc <= 1.0, "SOC must never exceed 1.0, got {}", ev.soc);
    }
    assert!(
        (ev.soc - 1.0).abs() < 1e-9,
        "SOC should be 1.0 after 600 min of charging from 0.5"
    );

    // Discharge from low SOC with a large drive
    let mut raw2 = base_raw();
    raw2.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw2.insert(KEY_INITIAL_SOC.to_string(), 0.05.into());
    let config2 = ev_config(raw2);
    let mut ev2 = Ev::new(config2.clone());
    ev2.init(&config2, &env).unwrap();

    ev2.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    // Available = 0.05 * 60 = 3.0 kWh; try to drive 3.0 kWh exactly
    ev2.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 3.0 * 3.6e6,
    })
    .unwrap();
    assert!(
        ev2.soc >= 0.0,
        "SOC must never go below 0.0, got {}",
        ev2.soc
    );
    assert!(
        ev2.soc.abs() < 1e-9,
        "SOC should be ~0.0 after draining remaining energy"
    );

    // A finite overdraw is truncated to the pack's remaining energy: SOC
    // lands exactly at 0 (never below), and the undeliverable remainder is
    // accounted as observable drive shortfall -- not silently dropped, and
    // not an error that would vanish into a warning string while the day's
    // profile kept reporting the dispatched energy.
    ev2.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 1.0 * 3.6e6,
    })
    .unwrap();
    assert!(
        ev2.soc.abs() < 1e-9,
        "overdraw truncates to available: SOC must land exactly at 0, got {}",
        ev2.soc
    );
    {
        let expected_j = (4.0f64 - 0.05 * 60.0 * capacity_derate_at(10.0)) * 3.6e6;
        assert!(
            (ev2.drive_shortfall_j - expected_j).abs() < 1e-6,
            "the undeliverable remainder must be accounted, not dropped: \
             expected {expected_j}, got {}",
            ev2.drive_shortfall_j
        );
    }
    let mut ports = PortSlots::default();
    ev2.step(&env, Duration::minutes(1), &mut ports).unwrap();
    {
        let want = (4.0f64 - 0.05 * 60.0 * capacity_derate_at(10.0)) * 3.6e6;
        assert!(
            (ev2.telemetry().get("drive_shortfall_kwh").unwrap() - want).abs() < 1e-6,
            "the drive shortfall must be published as observable telemetry: \
             expected {want}, got {}",
            ev2.telemetry().get("drive_shortfall_kwh").unwrap()
        );
    }
}

/// The shortfall is cumulative (successive overdraws sum, not last-write)
/// and survives a checkpoint round-trip -- the checkpoint schema gained the
/// field (v4), so a save/load must not silently reset the accounting.
#[test]
fn drive_shortfall_accumulates_and_survives_checkpoint() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.05.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    // Available = 0.05 × usable capacity (rated × the temperature derate
    // at the unpinned 10 °C ambient initialization); first drive overdraws,
    // second (at SOC 0) is entirely undeliverable.
    let available = 0.05 * 60.0 * capacity_derate_at(10.0);
    ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 4.0 * 3.6e6,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 2.0 * 3.6e6,
    })
    .unwrap();
    assert!(
        (ev.drive_shortfall_j - (6.0 - available) * 3.6e6).abs() < 1e-3,
        "successive shortfalls must accumulate to 6.0 − available kWh \
         ({available:.4}), got {} J",
        ev.drive_shortfall_j
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();
    assert!(
        (restored.drive_shortfall_j - ev.drive_shortfall_j).abs() < 1e-12,
        "checkpoint round-trip must preserve the cumulative shortfall"
    );
    assert_eq!(restored.soc, 0.0);
    // Double round-trip: bytes identical (no field dropped on re-save).
    assert_eq!(state, restored.save_state().unwrap());
}

/// Connection state transitions: HomePluggedIn -> AwayPluggedIn must be rejected
/// (must go through Disconnected).
#[test]
fn connection_state_transitions_are_valid() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(ev.connection_state, EvConnectionState::HomePluggedIn);

    // HomePluggedIn -> Disconnected: valid
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    assert_eq!(ev.connection_state, EvConnectionState::Disconnected);

    // Disconnected -> HomePluggedIn: valid
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::HomePluggedIn,
    })
    .unwrap();
    assert_eq!(ev.connection_state, EvConnectionState::HomePluggedIn);

    // HomePluggedIn -> AwayPluggedIn: REJECTED (must disconnect first)
    let err = ev
        .apply_control_unchecked(&ControlSignal::EvPlugIn {
            state: EvConnectionState::AwayPluggedIn,
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("disconnect first"),
        "direct HomePluggedIn -> AwayPluggedIn should be rejected: {err}"
    );

    // Go through Disconnected to AwayPluggedIn
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    assert_eq!(ev.connection_state, EvConnectionState::AwayPluggedIn);

    // AwayPluggedIn -> HomePluggedIn: REJECTED
    let err = ev
        .apply_control_unchecked(&ControlSignal::EvPlugIn {
            state: EvConnectionState::HomePluggedIn,
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("disconnect first"),
        "direct AwayPluggedIn -> HomePluggedIn should be rejected: {err}"
    );
}

/// Pack heating during a charge session is I²R through the cell resistance
/// -- the only cell heat the electrical model produces -- never the charger's
/// AC→DC conversion loss. Pre-fix, `(1−η)·P` (720 W here) was injected into
/// the pack, producing a 129.6 K rise in one hour; the physical I²R at
/// Level 2 currents is O(10 W), a ~1 K rise into this test's 20 kJ/K mass
/// (sub-kelvin into a real ~384 kJ/K pack).
#[test]
fn charge_session_pack_heating_is_i2r_only() {
    let mut raw = base_raw();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    raw.insert(KEY_THERMAL_MASS_J_PER_K.to_string(), 20_000.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let temp_before = ev.battery_temp_c;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::from_secs(3600), &mut ports)
        .unwrap();

    let power_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(power_w > 0.0, "EV should be charging");

    // The I²R magnitude rule: single-digit watts at Level 2 -- two orders of
    // magnitude below the conversion loss (720 W) the pre-fix model
    // attributed to the pack.
    let ohmic_w = ev.telemetry().get("ohmic_loss_w").unwrap();
    assert!(
        (1.0..20.0).contains(&ohmic_w),
        "I2R at Level 2 currents must be O(10 W), got {ohmic_w} W -- \
         conversion losses are being attributed to the pack again"
    );

    // ΔT = Q·dt/C exactly, from the reported ohmic loss.
    let actual_dt = ev.battery_temp_c - temp_before;
    let expected_dt = ohmic_w * 3600.0 / 20_000.0;
    assert!(
        (actual_dt - expected_dt).abs() < 1e-9,
        "pack rise must equal I2R·dt/C = {expected_dt} K, got {actual_dt} K"
    );
    // Single-digit kelvin, never the 129.6 K of the conversion-loss model.
    assert!(
        actual_dt < 10.0,
        "a one-hour Level 2 session must warm the pack single-digit kelvin \
         (into this 20 kJ/K mass), got {actual_dt} K"
    );
}

// ── Full lifecycle tests ───────────────────────────────────────────

#[test]
fn ev_full_day_lifecycle() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.5.into());
    raw.insert(KEY_THERMAL_MASS_J_PER_K.to_string(), 20_000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let dt = Duration::minutes(1);
    let total_steps = 1500;

    // Step 0: SOC = 0.50
    assert!(
        (ev.soc - 0.50).abs() < 1e-9,
        "initial SOC should be 0.50, got {}",
        ev.soc
    );

    // Phase 1: charge from SOC 0.50 to full.
    // Minutes to full = (1.0 - 0.5) * 60 kWh / (7.2 kW * 0.9 η) * 60 min/h ≈ 278 min
    let charge_steps = 278;
    let mut prev_soc = ev.soc;
    for step in 0..charge_steps {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
        if ev.soc < 1.0 {
            assert!(
                ev.soc >= prev_soc,
                "SOC must increase monotonically during charging (step {step}): {prev_soc} -> {}",
                ev.soc
            );
        }
        prev_soc = ev.soc;
    }

    // Step 277 (after 278 steps): SOC should be close to 1.0
    assert!(
        (ev.soc - 1.0).abs() < 0.02,
        "after 278 1-min charging steps SOC should be ~1.0, got {}",
        ev.soc
    );

    // Phase 2 (steps 278..480): HomePluggedIn, battery full, no power draw
    for _ in 278..480 {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
    }
    assert!(
        (ev.soc - 1.0).abs() < 1e-9,
        "SOC should stay 1.0 when full, got {}",
        ev.soc
    );
    assert_eq!(
        ev.telemetry().get("active_power_kw"),
        Some(0.0),
        "no power draw when battery full"
    );

    // Phase 3 (step 480): Departure -- disconnect then drive
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 9.75 * 3.6e6,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, dt, &mut ports).unwrap();

    let expected_soc_after_drive = 1.0 - 9.75 / 60.0;
    assert!(
        (ev.soc - expected_soc_after_drive).abs() < 0.01,
        "SOC after 9.75 kWh drive should be ~{expected_soc_after_drive:.4}, got {}",
        ev.soc
    );

    // Phase 4 (steps 481..1080): Disconnected/Away, SOC stable, thermal decay only
    let soc_before_away = ev.soc;
    for _ in 481..1080 {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
        assert_eq!(
            ev.telemetry().get("active_power_kw"),
            Some(0.0),
            "no grid power when disconnected"
        );
    }
    assert!(
        (ev.soc - soc_before_away).abs() < 1e-9,
        "SOC should not change while disconnected: was {soc_before_away}, now {}",
        ev.soc
    );

    // Phase 5 (step 1080): Arrival -- reconnect
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::HomePluggedIn,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, dt, &mut ports).unwrap();

    assert_eq!(
        ev.connection_state,
        EvConnectionState::HomePluggedIn,
        "should be HomePluggedIn after arrival"
    );

    // Phase 6 (steps 1081..1500): HomePluggedIn, charging back toward full
    for _ in 1081..total_steps {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
    }

    assert!(
        (ev.soc - 1.0).abs() < 0.02,
        "SOC should be close to 1.0 after final charging phase, got {}",
        ev.soc
    );
}

#[test]
fn ev_energy_accounting_closed() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let dt = Duration::minutes(1);
    let soc_start = ev.soc;
    let mut total_grid_j = 0.0;

    for _ in 0..600 {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
        let power = ev.telemetry().get("active_power_kw").unwrap_or(0.0);
        if power > 0.0 {
            total_grid_j += power * dt.as_secs_f64();
        }
    }

    let soc_change = ev.soc - soc_start;
    let expected_grid_j = soc_change * ev.battery_capacity_j / ev.charging_efficiency;
    let error_j = (total_grid_j - expected_grid_j).abs();
    let tolerance_j = 0.02 * ev.battery_capacity_j;

    assert!(
        error_j < tolerance_j,
        "energy accounting error {error_j:.3} kWh exceeds 2% of capacity ({tolerance_j:.1} kWh). \
         Grid total: {total_grid_j:.3} kWh, expected: {expected_grid_j:.3} kWh, \
         SOC: {soc_start:.4} -> {:.4}",
        ev.soc
    );
}

#[test]
fn ev_soc_decreases_during_driving() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let drive_j = 15.0 * 3.6e6; // 15 kWh, in J
    // The drive debits against the signal-time usable capacity; its own
    // I²R heat (a 15 kWh one-minute burst is a ~900 kW discharge) warms
    // the pack within the step, so the post-step capacity differs.
    let cap_at_drive = ev.battery_capacity_j;
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvDrive { energy_j: drive_j })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();

    let expected_soc = 0.8 - drive_j / cap_at_drive;
    assert!(
        (ev.soc - expected_soc).abs() < 0.01,
        "SOC after the 15 kWh drive should be ~{expected_soc:.4}, got {}",
        ev.soc
    );
    assert!(
        ev.soc < 0.8,
        "SOC must decrease after driving, got {}",
        ev.soc
    );
}

#[test]
fn ev_connection_state_transitions() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert_eq!(ev.telemetry().get("connection_state"), Some(0.0));
    assert_eq!(ev.connection_state, EvConnectionState::HomePluggedIn);

    // HomePluggedIn → Disconnected (departure)
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert_eq!(
        ev.telemetry().get("connection_state"),
        Some(TELEMETRY_STATE_DISCONNECTED)
    );
    assert_eq!(ev.connection_state, EvConnectionState::Disconnected);

    // Disconnected → AwayPluggedIn (away charging)
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert_eq!(ev.telemetry().get("connection_state"), Some(1.0));
    assert_eq!(ev.connection_state, EvConnectionState::AwayPluggedIn);

    // AwayPluggedIn → Disconnected (leaving away charger)
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert_eq!(
        ev.telemetry().get("connection_state"),
        Some(TELEMETRY_STATE_DISCONNECTED)
    );

    // Disconnected → HomePluggedIn (arrival)
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::HomePluggedIn,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert_eq!(ev.telemetry().get("connection_state"), Some(0.0));
    assert_eq!(ev.connection_state, EvConnectionState::HomePluggedIn);
}

#[test]
fn ev_drive_after_full_day_charging() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let dt = Duration::minutes(1);
    for _ in 0..1440 {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
    }

    assert!(
        (ev.soc - 1.0).abs() < 1e-9,
        "EV should be fully charged after 24h, got SOC {}",
        ev.soc
    );

    // The drive debits against the signal-time usable capacity (rated ×
    // SOH × the temperature derate at the ambient-resolved pack temperature).
    let cap_at_drive = ev.battery_capacity_j;
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 10.0 * 3.6e6,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, dt, &mut ports).unwrap();

    // The drive's own I²R heat is real physics and several kelvin here: a
    // 10 kWh burst in one 1-minute step is a ~600 kW discharge (~1700 A
    // into the pack), so the post-step capacity reflects a warmer pack than
    // the signal-time divisor the debit correctly used.
    let expected_soc = 1.0 - 10.0 * 3.6e6 / cap_at_drive;
    assert!(
        (ev.soc - expected_soc).abs() < 0.01,
        "SOC after drive should be ~{expected_soc:.4}, got {}",
        ev.soc
    );
}

#[test]
fn ev_insufficient_charge_before_departure() {
    // Start with very low SOC (0.05) and drive exactly all available energy.
    // SOC must clamp at 0.0 rather than going negative.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.05.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let dt = Duration::minutes(1);
    for _ in 0..10 {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
    }

    // Drive nearly all available energy; subtract epsilon to avoid f64
    // boundary where implementation's `kwh > available` guard could
    // reject the call due to rounding.
    let drive_j = ev.soc * ev.battery_capacity_j - 1e-9;
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: drive_j / 3.6e6,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, dt, &mut ports).unwrap();

    assert!(
        ev.soc >= 0.0,
        "SOC must not go negative after full available energy drive, got {}",
        ev.soc
    );
    assert!(
        ev.soc < 0.1,
        "SOC should be near 0.0 after exhausting battery, got {}",
        ev.soc
    );
}

#[test]
fn ev_soc_curve_monotonic_during_charging() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let dt = Duration::minutes(1);
    let mut sampled_socs: Vec<f64> = vec![ev.soc];

    for step in 0..400 {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
        if step % 10 == 9 {
            sampled_socs.push(ev.soc);
        }
    }

    for window in sampled_socs.windows(2) {
        assert!(
            window[1] >= window[0] - 1e-9,
            "SOC decreased during charging: {:.6} -> {:.6}",
            window[0],
            window[1]
        );
    }

    for &soc in &sampled_socs {
        assert!(
            (0.0..=1.0).contains(&soc),
            "SOC out of bounds [0, 1]: {soc}"
        );
    }
}

/// Departure at midnight (departure_hour = 0.0) exercises the day-wrapping
/// boundary in the BMS ready-by scheduler.
///
/// Physics: 60 kWh battery, 7.2 kW L2 charger, η = 0.9.
/// SOC = 0.2 is below the CC-CV transition SOC (0.85), so no taper applies.
/// Effective charge rate = 7.2 * 0.9 = 6.48 kW effective throughput.
/// SOC deficit = 0.9 - 0.2 = 0.7; hours_needed = 0.7 * 60 / 6.48 ≈ 6.48 h.
///
/// At 12:00 (noon), hours_until_deadline = 24 - 12 + 0 = 12 h > 6.48 h → BMS delays.
/// At 20:00, hours_until_deadline = 24 - 20 + 0 = 4 h < 6.48 h → BMS charges immediately.
/// The 1440-step boundary corresponds to a full 24-hour simulation day.
#[test]
fn ev_departure_at_step_boundary() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    // Departure at midnight (0.0 h) -- the step-1440 boundary case
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 0.0,
        target_soc: 0.9,
    })
    .unwrap();

    // At 12:00: 12 h until midnight, only 7.63 h needed → the proportional
    // pace is the deficit spread over the remaining 12 h (well under
    // rated; the pre-fix bang-bang model held zero here).
    env.current_time = dt(2026, 1, 1, 12, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    let power_early = ev.telemetry().get("active_power_kw").unwrap();
    {
        let deficit_j = (0.9 - ev.soc) * ev.battery_capacity_j;
        let expected_w = (deficit_j / (12.0 * 3600.0) / 0.9).min(7200.0);
        assert!(
            (power_early - expected_w).abs() < expected_w * 1e-2,
            "the midnight deadline paces the deficit over the remaining 12 h \
             (~{expected_w} W), got {power_early} W"
        );
    }

    // At 20:00: 4 h until midnight but 7.63 h needed → BMS charges immediately
    ev.soc = 0.2;
    env.current_time = dt(2026, 1, 1, 20, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    let power_urgent = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power_urgent > 0.0,
        "BMS should charge at 20:00 for midnight departure (only 4 h remaining, needs 7.63 h)"
    );

    // Run 1440 1-minute steps (one full simulated day boundary) to verify the
    // midnight departure_hour=0.0 wrapping does not corrupt SOC or produce
    // negative power at any step.
    for step in 0..1440usize {
        assert!(step < 2000, "step loop diverged");
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
        assert!(
            ev.soc >= 0.0 && ev.soc <= 1.0,
            "SOC out of bounds at step {step}: {}",
            ev.soc
        );
        assert!(
            ports.electrical.load_power_w >= 0.0,
            "load_power_w must be non-negative at step {step}: {}",
            ports.electrical.load_power_w
        );
    }
    // With static env time 20:00, the BMS charges until hours_needed drops below
    // hours_until_deadline (4 h), then delays. SOC must be above initial 0.2 and
    // within [0, 1].
    assert!(
        ev.soc > 0.2,
        "after 1440 min starting from urgent state SOC must be above initial 0.2, got {}",
        ev.soc
    );
    assert!(ev.soc <= 1.0, "SOC must not exceed 1.0, got {}", ev.soc);
}

/// The `Equipment::ev_connection_state` hook mirrors the connection-state
/// telemetry the observation vocabulary reads: the three states map to
/// their own values, so `ev_connected` / `ev_connected_soc` can
/// distinguish them without parsing the numeric telemetry code.
#[test]
fn ev_connection_state_hook_matches_the_published_state() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    assert_eq!(
        crate::Equipment::ev_connection_state(&ev),
        Some(EvConnectionState::HomePluggedIn)
    );

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    assert_eq!(
        crate::Equipment::ev_connection_state(&ev),
        Some(EvConnectionState::Disconnected)
    );

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    assert_eq!(
        crate::Equipment::ev_connection_state(&ev),
        Some(EvConnectionState::AwayPluggedIn)
    );
}
