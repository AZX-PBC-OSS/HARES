use super::*;

// ── Physics tests (preserved) ─────────────────────────────────────

#[test]
fn no_power_when_disconnected() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    assert_eq!(ev.telemetry().get("active_power_kw"), Some(0.0));
    assert_eq!(
        ev.telemetry().get("connection_state"),
        Some(TELEMETRY_STATE_DISCONNECTED)
    );
    assert_eq!(ports.electrical.load_power_w, 0.0);
}

/// An explicit L1 rating below the 1,800 W preset default is honored
/// verbatim: no level band clamps a configured sub-default L1 rating up.
#[test]
fn l1_sub_default_configured_power_is_honored() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGING_LEVEL.to_string(), "L1".into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 1400.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let p = ev.telemetry().get("active_power_kw").unwrap();
    assert!((p - 1400.0).abs() < 1e-9);
}

#[test]
fn l2_constant_power_and_linear_taper() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let p_low_soc = ev.telemetry().get("active_power_kw").unwrap();
    assert!((p_low_soc - 7200.0).abs() < 1e-6);

    ev.soc = 0.99;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let p_taper = ev.telemetry().get("active_power_kw").unwrap();
    assert!(p_taper > 0.0);
    assert!(p_taper < 7200.0);

    ev.soc = 1.0;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let p_full = ev.telemetry().get("active_power_kw").unwrap();
    assert_eq!(p_full, 0.0);
}

#[test]
fn partial_bus_availability_scales_ev_charge_heater_and_soc_together() {
    let mut raw = base_raw();
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 1000.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 30.0.into());
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 6000.0.into());
    let config = ev_config(raw);
    let run = |state: &EnvironmentState| {
        let mut ev = Ev::new(config.clone());
        ev.init(&config, state).unwrap();
        ev.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: Some(4000.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        ev.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
            local_net_w: Some(-20_000.0),
            ..Default::default()
        })
        .unwrap();
        let mut ports = PortSlots::default();
        ev.step(state, Duration::minutes(1), &mut ports).unwrap();
        (ev, ports)
    };

    let full = run(&sample_env());
    let mut transfer_env = sample_env();
    transfer_env.grid.voltage_pu = 0.0;
    transfer_env.grid.island_bus_voltage_pu = Some(1.0);
    transfer_env.grid.main_energized_fraction = 0.5;
    let partial = run(&transfer_env);

    let full_power = full.1.electrical.load_power_w;
    let partial_power = partial.1.electrical.load_power_w;
    assert!(full_power > 0.0);
    assert!((partial_power - full_power * 0.5).abs() < 1e-9);
    let full_soc_gain = full.0.soc - 0.2;
    let partial_soc_gain = partial.0.soc - 0.2;
    assert!(full_soc_gain > 0.0);
    assert!(
        (partial_soc_gain - full_soc_gain * 0.5).abs() < 1e-12,
        "SOC gain must follow the same fraction as port energy: full {full_soc_gain}, partial {partial_soc_gain}"
    );
    let full_heater = full.0.heater_draw_w;
    let partial_heater = partial.0.heater_draw_w;
    assert!(full_heater > 0.0);
    assert!((partial_heater - full_heater * 0.5).abs() < 1e-9);
    let full_q = full.1.electrical.reactive_power_var;
    assert!(full_q > 0.0);
    assert!(
        (partial.1.electrical.reactive_power_var - full_q * 0.5).abs() < 1e-9,
        "reactive delivery and the kVA ceiling must scale with active service"
    );
    assert!(
        (partial.1.electrical.switchover_unserved_w - (full_power - partial_power)).abs() < 1e-9
    );
}

#[test]
fn partial_bus_availability_applies_the_island_surplus_cap_once() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let mut transfer_env = sample_env();
    transfer_env.grid.voltage_pu = 0.0;
    transfer_env.grid.island_bus_voltage_pu = Some(1.0);
    transfer_env.grid.main_energized_fraction = 0.5;
    ev.init(&config, &transfer_env).unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 5000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
        local_net_w: Some(-1000.0),
        ..Default::default()
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&transfer_env, Duration::minutes(1), &mut ports)
        .unwrap();

    assert!(
        (ports.electrical.load_power_w - 1000.0).abs() < 1e-9,
        "the half-step command is 2500 W and the scaled surplus is 1000 W; \
         the binding cap must deliver 1000 W, got {} W",
        ports.electrical.load_power_w
    );
    assert!(
        (ports.electrical.switchover_unserved_w - 1000.0).abs() < 1e-9,
        "the capped full-step demand is 2000 W, so half is transfer-unserved"
    );
}

#[test]
fn negative_power_setpoint_rejected_without_v2l_or_v2g() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let err = ev
        .apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -1000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap_err();

    assert!(
        err.to_string().contains("v2l_enabled or v2g_enabled"),
        "expected rejection message, got: {err}"
    );
}

#[test]
fn save_load_preserves_trajectory() {
    let config = ev_config(base_raw());
    let env = sample_env();
    let mut a = Ev::new(config.clone());
    a.init(&config, &env).unwrap();

    for _ in 0..50 {
        let mut ports = PortSlots::default();
        a.step(&env, Duration::minutes(5), &mut ports).unwrap();
    }

    let checkpoint = a.save_state().unwrap();
    let mut b = Ev::new(config.clone());
    b.init(&config, &env).unwrap();
    b.load_state(&checkpoint).unwrap();

    for _ in 0..120 {
        let mut pa = PortSlots::default();
        let mut pb = PortSlots::default();
        a.step(&env, Duration::minutes(5), &mut pa).unwrap();
        b.step(&env, Duration::minutes(5), &mut pb).unwrap();
        assert_eq!(a.telemetry().get("soc"), b.telemetry().get("soc"));
        assert_eq!(
            a.telemetry().get("active_power_kw"),
            b.telemetry().get("active_power_kw")
        );
    }
}

#[test]
fn hpxml_range_to_capacity_derivation_uses_verified_constant() {
    let mut raw = base_raw();
    raw.remove(KEY_CAPACITY_J);
    raw.insert(KEY_RANGE_M.to_string(), 321868.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    assert!((ev.battery_capacity_j - 65.0 * 3.6e6 * capacity_derate_at(10.0)).abs() < 1e-3);
}

#[test]
fn update_control_reports_charging_when_connected_and_drawing_power() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(ev.update_control(&env), OperatingMode::Charging);
}

#[test]
fn registry_registration_creates_ev() {
    let registry = EquipmentRegistry::new();

    let eq = registry
        .create("EV", ev_config(base_raw()))
        .expect("EV registered");
    assert_eq!(eq.descriptor().equipment_type, "EV");
    assert_eq!(eq.descriptor().stage, ExecutionStage::Electrical);
}

#[test]
fn apply_soc_target_limits_charging() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let max_soc = 0.3;
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: max_soc,
        min_soc: None,
        max_soc: Some(max_soc),
    })
    .unwrap();

    for _ in 0..100 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(5), &mut ports).unwrap();
    }

    const SOC_FLOAT_TOL: f64 = 1e-3;
    assert!(
        ev.soc <= max_soc + SOC_FLOAT_TOL,
        "SOC {} should not exceed max_soc {} (+ tol {})",
        ev.soc,
        max_soc,
        SOC_FLOAT_TOL,
    );
}

#[test]
fn l1_8amp_mode_is_supported() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGING_LEVEL.to_string(), "L1".into());
    raw.insert(KEY_L1_CURRENT_A.to_string(), 8.0.into());
    raw.insert(KEY_L1_VOLTAGE_V.to_string(), 120.0.into());
    let config = ev_config(raw);

    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let p = ev.telemetry().get("active_power_kw").unwrap();
    assert!((p - 960.0).abs() < 1e-9);
}

#[test]
fn ohmic_heat_nonzero_during_active_charging() {
    let mut raw = base_raw();
    raw.insert(KEY_EFFICIENCY.to_string(), 0.85.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    raw.insert(KEY_THERMAL_MASS_J_PER_K.to_string(), 20_000.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let temp_before = ev.battery_temp_c;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(power_w > 0.0, "EV should be charging");
    assert!(
        ev.battery_temp_c > temp_before,
        "battery should warm from ohmic losses (efficiency < 1)"
    );
}

#[test]
fn l1_configured_power_is_respected_not_hardcoded() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGING_LEVEL.to_string(), "L1".into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 1800.0.into());
    raw.remove(KEY_L1_CURRENT_A);
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    assert!(
        (ev.rated_power_w - 1800.0).abs() < 1e-9,
        "L1 rated_power_w should reflect configured max_charging_power_w=1800, got {}",
        ev.rated_power_w
    );

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let p = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (p - 1800.0).abs() < 1e-6,
        "L1 step power should be 1.8 kW when configured, got {}",
        p
    );
}

/// A configured `max_charging_power_w` is honored verbatim: no level band
/// rewrites it, `resolved_parameters()` reports it exactly, and the first
/// charging step draws it. Covers a 15 kW L2, a 2.3 kW L2 (below the old
/// 3.6 kW floor), a 3.68 kW L1 (above the old 1.8 kW ceiling), and a
/// 1.92 kW L1, and confirms no equipment warning is raised.
#[test]
fn configured_max_charging_power_is_honored_verbatim() {
    for (level, max_w) in [
        ("L2", 15_000.0),
        ("L2", 2_300.0),
        ("L1", 3_680.0),
        ("L1", 1_920.0),
    ] {
        let mut raw = base_raw();
        raw.insert(KEY_CHARGING_LEVEL.to_string(), level.into());
        raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), max_w.into());
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        let env = sample_env();
        ev.init(&config, &env).unwrap();

        assert!(
            (ev.rated_power_w - max_w).abs() < 1e-9,
            "{level} {max_w} W must not be rewritten, got {} W",
            ev.rated_power_w
        );
        assert!(
            (resolved_parameter(&ev, "max_charging_power_w") - max_w).abs() < 1e-9,
            "{level} {max_w} W must be reported unclamped"
        );

        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
        let p = ev.telemetry().get("active_power_kw").unwrap();
        assert!(
            (p - max_w).abs() < 1e-6,
            "{level} {max_w} W first step must draw it, got {p} W"
        );

        let mut warnings = Vec::new();
        ev.drain_warnings(&mut warnings);
        assert!(
            warnings.is_empty(),
            "a valid rating must not raise a clamp warning, got {warnings:?}"
        );
    }
}

/// A catalog vehicle whose L2 rating sits between the removed L1 and L2
/// bands (the 3.3 kW Nissan Leaf S) charges at its exact rating.
#[test]
fn catalog_leaf_30kwh_l2_rating_is_honored() {
    let spec = catalog::VehicleId::NissanLeaf30.spec();
    let cfg = EvConfig {
        capacity_j: spec.capacity_j(),
        charging_level: Some("L2".to_string()),
        max_charging_power_w: spec.charger_power_w(),
        initial_soc: Some(0.2),
        ..minimal_ev_config()
    };
    let config =
        crate::EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    assert!(
        (ev.rated_power_w - 3_300.0).abs() < 1e-9,
        "the Leaf's 3.3 kW L2 rating must not be rewritten, got {} W",
        ev.rated_power_w
    );
    assert!((resolved_parameter(&ev, "max_charging_power_w") - 3_300.0).abs() < 1e-9);

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let p = ev.telemetry().get("active_power_kw").unwrap();
    assert!((p - 3_300.0).abs() < 1e-6, "got {p} W");
}

/// An explicit L1 circuit (16 A at 230 V) sizes the home charge at
/// 3,680 W and the driver seed's `max_charge_w` agrees with it.
#[test]
fn l1_circuit_rating_drives_home_charge_and_driver_seed() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGING_LEVEL.to_string(), "L1".into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7_200.0.into());
    raw.insert(KEY_L1_CURRENT_A.to_string(), 16.0.into());
    raw.insert(KEY_L1_VOLTAGE_V.to_string(), 230.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let p = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (p - 3_680.0).abs() < 1e-6,
        "16 A at 230 V is 3,680 W, got {p} W"
    );

    match ev.actor_seed() {
        Some(crate::ActorSeed::Ev { max_charge_w, .. }) => assert!(
            (max_charge_w - 3_680.0).abs() < 1e-9,
            "the driver seed must carry the L1 circuit rating, got {max_charge_w} W"
        ),
        other => panic!("expected an EV actor seed, got {other:?}"),
    }
}

/// The home L1 circuit limit caps home charging (8 A at 120 V = 960 W on
/// a 7.2 kW rated vehicle) and the driver seed, while the away EVSE caps
/// at `min(away_charger_power_w, rated_power_w)` rather than the home L1
/// circuit.
#[test]
fn l1_circuit_limit_applies_at_home_not_at_away_evse() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGING_LEVEL.to_string(), "L1".into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7_200.0.into());
    raw.insert(KEY_L1_CURRENT_A.to_string(), 8.0.into());
    raw.insert(KEY_L1_VOLTAGE_V.to_string(), 120.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let home_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (home_w - 960.0).abs() < 1e-6,
        "the home L1 circuit caps at 960 W, got {home_w} W"
    );
    match ev.actor_seed() {
        Some(crate::ActorSeed::Ev { max_charge_w, .. }) => assert!(
            (max_charge_w - 960.0).abs() < 1e-9,
            "the driver seed must carry the home EVSE rating, got {max_charge_w} W"
        ),
        other => panic!("expected an EV actor seed, got {other:?}"),
    }

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 50_000.0 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let away_w = ev.telemetry().get("away_charge_power_kw").unwrap();
    assert!(
        (away_w - 7_200.0).abs() < 1e-6,
        "the away EVSE caps at min(50,000 W away, 7,200 W rated), got {away_w} W"
    );
}

/// A 22 kW vehicle with no explicit apparent-power rating derives
/// `charger_capacity_va` from the unclamped rated power (22,000 VA), not
/// from a level band.
#[test]
fn l2_22kw_defaults_charger_capacity_va_to_rated_power() {
    let cfg = EvConfig {
        charging_level: Some("L2".to_string()),
        max_charging_power_w: 22_000.0,
        initial_soc: Some(0.2),
        ..minimal_ev_config()
    };
    let config =
        crate::EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    assert!(
        (ev.charger_capacity_va - 22_000.0).abs() < 1e-9,
        "omitted charger_capacity_va must default to the 22,000 W rating, got {} VA",
        ev.charger_capacity_va
    );

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 20_000.0,
        reactive_power_var: Some(10_000.0),
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(20_000.0));
    let expected_q = (22_000_f64.powi(2) - 20_000_f64.powi(2)).sqrt();
    let actual_q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    assert!(
        (actual_q - expected_q).abs() < 1e-6,
        "22,000 VA at 20,000 W leaves {expected_q} VAR of headroom, got {actual_q} VAR"
    );
}

#[test]
fn thermal_decay_occurs_when_disconnected() {
    let mut raw = base_raw();
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 30.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 4.0.into());
    raw.insert(KEY_THERMAL_MASS_J_PER_K.to_string(), 20_000.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 0.0;
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    for _ in 0..100 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    }

    assert!(
        ev.battery_temp_c < 30.0,
        "battery should cool toward ambient when disconnected, got {}C",
        ev.battery_temp_c
    );
    assert_eq!(
        ev.telemetry().get("active_power_kw"),
        Some(0.0),
        "no grid power when disconnected"
    );
}

#[test]
fn cold_temperature_blocks_charging_without_heater() {
    // Heater pinned off: the subject is the plating-cutoff charge block
    // itself -- the preconditioning path that pairs with it has its own
    // coverage (battery_heater_warms_pack_while_cold_derate_blocks_charging
    // and the heater tests below).
    let mut raw = base_raw();
    raw.insert(
        KEY_BATTERY_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(-5.0),
    );
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(30), &mut ports).unwrap();
    assert_eq!(ev.telemetry().get("active_power_kw"), Some(0.0));
    assert_eq!(ev.telemetry().get("charge_derate"), Some(0.0));
}

/// The additional-load identity (pre-fix pin was the defective physics:
/// heater draw was deducted from the charge leg's DC, slowing SOC gain
/// while the charger billed it). With the heater as a pack-side DC load
/// covered by the charger's raised import, the pack-side charge rate --
/// and therefore the SOC gain -- is identical to the no-heater case while
/// the cap is slack, and the port draws the heater's AC-equivalent on top.
#[test]
fn heater_draw_bills_ac_equivalent_without_slowing_pack_charge_rate() {
    // Cold band (−2..10 °C): charging and preconditioning run together;
    // the supply cap stays slack (0.6 kW charge + 1.33 kW heater ≪ 7.2 kW
    // rating), which is the identity's precondition -- at a binding cap the
    // clamp legitimately diverges and is covered separately.
    let heater_w = 1200.0_f64;
    let eta = 0.9_f64;

    let mut raw = base_raw();
    raw.insert(
        KEY_BATTERY_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(-1.0),
    );
    raw.insert(
        KEY_MIN_CHARGE_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(-2.0),
    );
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), heater_w.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    let soc_before = ev.soc;

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let soc_delta_with_heater = ev.soc - soc_before;
    let power_with_heater = ev.telemetry().get("active_power_kw").unwrap();

    let mut raw_no_heater = base_raw();
    raw_no_heater.insert(
        KEY_BATTERY_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(-1.0),
    );
    raw_no_heater.insert(
        KEY_MIN_CHARGE_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(-2.0),
    );
    raw_no_heater.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw_no_heater.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config_no_heater = ev_config(raw_no_heater);
    let mut ev_no_heater = Ev::new(config_no_heater.clone());
    ev_no_heater.init(&config_no_heater, &sample_env()).unwrap();
    let soc_before_no_heater = ev_no_heater.soc;
    let mut ports = PortSlots::default();
    ev_no_heater
        .step(&env, Duration::minutes(60), &mut ports)
        .unwrap();
    let soc_delta_no_heater = ev_no_heater.soc - soc_before_no_heater;
    let power_no_heater = ev_no_heater.telemetry().get("active_power_kw").unwrap();

    // Same pack-side charge rate → same SOC gain.
    assert!(
        (soc_delta_with_heater - soc_delta_no_heater).abs() < 1e-9,
        "SOC gain must equal the no-heater case while the cap is slack: \
         {soc_delta_with_heater} vs {soc_delta_no_heater}"
    );
    // Port power is higher by exactly the heater's AC-equivalent (W).
    let heater_ac_eq_w = heater_w / eta;
    assert!(
        (power_with_heater - power_no_heater - heater_ac_eq_w).abs() < 1e-6,
        "port draw must exceed the no-heater case by the heater's \
         AC-equivalent ({heater_ac_eq_w} kW): {power_with_heater} vs \
         {power_no_heater}"
    );
    assert!(ev.telemetry().get("heater_power_w").unwrap() > 0.0);
}

#[test]
fn heater_only_grid_draw_when_fully_cold_derated() {
    // UA pinned to 0 so the warming assertion is attributable to the heater
    // alone (ambient coupling would otherwise confound it).
    let mut raw = base_raw();
    raw.insert(
        KEY_BATTERY_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(-5.0),
    );
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 500.0.into());
    raw.insert(
        KEY_HEATER_THRESHOLD_C.to_string(),
        crate::config::ConfigValue::Float(-4.0),
    );
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    let soc_before = ev.soc;
    let temp_before = ev.battery_temp_c;

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    // The heater is a pack-side DC load fed by the charger's raised import:
    // the port bills the heater's AC-equivalent (heater_dc / η), and the
    // pack nets exactly zero -- the cells neither gain nor lose while the
    // heater warms them. The pre-fix identity (port = heater nameplate)
    // omitted the η conversion.
    let power_w = ev.telemetry().get("active_power_kw").unwrap();
    let expected_heater_ac_w = 500.0 / 0.9;
    assert!(
        (power_w - expected_heater_ac_w).abs() < 1e-6,
        "grid draw should equal the heater's AC-equivalent ({expected_heater_ac_w} W), \
         got {power_w} W"
    );
    assert_eq!(
        ev.soc, soc_before,
        "SOC must not change when charge_derate=0 (heater-only state: the \
         charger's raised import covers the heater, netting the pack to zero)"
    );
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        500.0,
        "heater telemetry reports the actual post-cap draw"
    );
    // The heater actually warms the pack (a gate that keys heater heat on
    // charge power bills energy while warming nothing exactly when warming
    // is needed -- below the charge cutoff).
    // The tiny extra beyond Q_heater·dt/C -- there is none: the pack nets
    // zero in this state, so no current crosses the cell internal
    // resistance. The heater is a parallel DC load on the charger bus
    // (not a series element through the cells); its heat reaches the
    // pack through the thermal equation, and a nonzero ohmic loss here
    // would count the heater's current as cell heating while SOC nets it
    // out of the pack -- the same heat-misattribution class D2 closed
    // (one effect, attributed once).
    let delta_k = ev.battery_temp_c - temp_before;
    let mass = ev.thermal_mass_j_per_k;
    let ohmic_w = ev.telemetry().get("ohmic_loss_w").unwrap();
    assert_eq!(
        ohmic_w, 0.0,
        "the heater-only state nets the cells to zero current -- its I2R must be exactly zero, got {ohmic_w} W"
    );
    let expected_delta_k = 500.0 * 900.0 / mass;
    assert!(
        (delta_k - expected_delta_k).abs() < 1e-9,
        "heater-only step must warm the pack by Q_heater·dt/C = \
         {expected_delta_k} K, got {delta_k} K"
    );
}

/// The charging arm's I²R basis is the cells' net DC power alone: while
/// connected the heater is a parallel DC load on the charger bus, so its
/// current never crosses the cell internal resistance and must not enter
/// the shared ohmic solve -- its heat reaches the pack through the thermal
/// equation instead. The heater-only face of this rule is pinned above
/// (ohmic exactly zero); this pins the charging face: with the supply cap
/// slack, a simultaneous charge + heater step reports the same cell ohmic
/// loss as the same step with the heater off. Feeding the heater-inclusive
/// bus draw to the solve (one current, attributed twice -- the D2 shape)
/// would add the heater's own I²R (~0.17 W at this 1.2 kW draw) on top of
/// the charge leg's ~0.03 W.
#[test]
fn heater_current_never_enters_cell_ohmic_loss_while_charging() {
    // Premise mirrors `heater_draw_bills_ac_equivalent_without_slowing_pack_charge_rate`:
    // cold derate band (−1 °C, ramp −2..10 °C → charge leg ≈ 0.6 kW), heater
    // 1.2 kW below its 0 °C threshold, supply cap slack (0.6 + 1.33 ≪ 7.2 kW
    // rating) -- the identity's precondition, so the charge leg is identical
    // with and without the heater and any ohmic difference is attribution,
    // not allocation.
    let ohmic_after_one_charge_step = |heater_w: f64| -> f64 {
        let mut raw = base_raw();
        raw.insert(
            KEY_BATTERY_TEMP_C.to_string(),
            crate::config::ConfigValue::Float(-1.0),
        );
        raw.insert(
            KEY_MIN_CHARGE_TEMP_C.to_string(),
            crate::config::ConfigValue::Float(-2.0),
        );
        raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
        raw.insert(KEY_HEATER_POWER_W.to_string(), heater_w.into());
        raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 0.0.into());
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        let env = sample_env();
        ev.init(&config, &env).unwrap();
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
        ev.telemetry().get("ohmic_loss_w").unwrap()
    };

    let with_heater = ohmic_after_one_charge_step(1200.0);
    let without_heater = ohmic_after_one_charge_step(0.0);
    assert!(
        without_heater > 0.0,
        "the charge leg's own I2R must be nonzero (premise guard: the charge leg flows)"
    );
    assert!(
        (with_heater - without_heater).abs() < 1e-6,
        "the heater's current must not enter the cell ohmic loss while connected: \
         charge + heater reported {with_heater} W vs charge-only {without_heater} W -- \
         the heater-inclusive bus draw is being fed to the I2R solve again \
         (one current, attributed twice)"
    );
}

// ── CC‑CV taper tests ────────────────────────────────────────────

#[test]
fn cc_cv_taper_no_derating_below_transition() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.8,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 3, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert!(
        ev.cc_cv_derating == 1.0,
        "SOC=0.5 is below transition, no CC‑CV taper should apply, got derating={}",
        ev.cc_cv_derating
    );
}

#[test]
fn cc_cv_taper_applies_above_transition() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.95.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 5.0,
        target_soc: 1.0,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 3, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert!(
        ev.cc_cv_derating < 1.0,
        "SOC=0.95 is above transition, CC‑CV taper should apply, got derating={}",
        ev.cc_cv_derating
    );
    let expected = 0.533;
    assert!(
        (ev.cc_cv_derating - expected).abs() < 0.01,
        "taper at SOC=0.95 should be ~{expected}, got {}",
        ev.cc_cv_derating
    );
}

#[test]
fn cc_cv_taper_omitted_when_lut_present() {
    let lut = make_4d_lut(&[(0.0, 1.0), (0.5, 1.0), (1.0, 0.0)]);
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.95.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 5.0,
        target_soc: 1.0,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 3, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(
        ev.cc_cv_derating, 1.0,
        "LUT present: CC‑CV derating must be 1.0 (LUT already captures power roll-off), got {}",
        ev.cc_cv_derating
    );
}

/// Verify the linear CC-CV taper produces the expected derating at SOC 0.88
/// (just above the 0.85 transition point). The old flat CC_CV_MARGIN=0.85
/// under-estimated charge time at this SOC by applying a 15% derate from the
/// start of the CV region; the new SOC-dependent taper at SOC 0.88 gives a
/// multiplier of 0.86 -- a small improvement over the old flat value, but
/// indicative of the fix's primary benefit (no derating below the transition,
/// tested separately in `cc_cv_taper_no_derating_below_transition`).
#[test]
fn soc_88_linear_taper_near_transition() {
    let mut raw = base_raw();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.88.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.90,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 0, 0, 0);

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert!(
        ev.cc_cv_derating < 1.0,
        "SOC=0.88 above transition, taper should apply, got derating={}",
        ev.cc_cv_derating
    );
    // Linear taper: t = (0.88 - 0.85) / 0.15 = 0.2
    // multiplier = 1.0 - 0.7 * 0.2 = 0.86
    let expected = 0.86;
    assert!(
        (ev.cc_cv_derating - expected).abs() < 0.01,
        "taper at SOC=0.88 should be ~{expected}, got {}",
        ev.cc_cv_derating
    );
}

/// Verify the taper multiplier helper at boundary points.
#[test]
fn cc_cv_taper_multiplier_boundaries() {
    use super::Ev;

    let ts = 0.85;

    assert_eq!(Ev::cc_cv_taper_multiplier(0.0, ts), 1.0);
    assert_eq!(Ev::cc_cv_taper_multiplier(ts, ts), 1.0);

    let at_full = Ev::cc_cv_taper_multiplier(1.0, ts);
    assert!(
        (at_full - CC_CV_MIN_MULTIPLIER).abs() < 1e-15,
        "taper at SOC=1.0 should be {CC_CV_MIN_MULTIPLIER}, got {at_full}"
    );

    let mid = Ev::cc_cv_taper_multiplier(0.925, ts);
    assert!(mid > CC_CV_MIN_MULTIPLIER && mid < 1.0);

    assert_eq!(Ev::cc_cv_taper_multiplier(1.0, 1.0), 1.0);
    assert_eq!(Ev::cc_cv_taper_multiplier(0.5, 1.0), 1.0);
}

#[test]
fn away_charges_to_ready_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    raw.insert(KEY_READY_SOC.to_string(), 0.8.into());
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
    ev.apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 7200.0 })
        .unwrap();

    for _ in 0..500 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(5), &mut ports).unwrap();
    }

    assert!(
        ev.soc >= 0.79 && ev.soc <= 0.81,
        "away charging should charge to ready_soc=0.8, got {}",
        ev.soc
    );
}
