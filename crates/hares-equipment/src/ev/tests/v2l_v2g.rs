use super::*;

// ── V2L mode tests ────────────────────────────────────────────────

#[test]
fn v2l_allows_negative_power_when_enabled_and_soc_above_reserve() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power < 0.0,
        "V2L should produce negative active_power_w, got {power}"
    );
    assert_eq!(ev.telemetry().get("v2l_active"), Some(1.0));
}

#[test]
fn partial_bus_availability_scales_v2l_export_and_soc_together() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.1.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 2000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let run = |state: &EnvironmentState| {
        let mut ev = Ev::new(config.clone());
        ev.init(&config, state).unwrap();
        ev.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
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

    let full_export = -full.1.electrical.generation_power_w;
    let partial_export = -partial.1.electrical.generation_power_w;
    assert!(full_export > 0.0);
    assert!((partial_export - full_export * 0.5).abs() < 1e-9);
    let full_soc_drop = 0.8 - full.0.soc;
    let partial_soc_drop = 0.8 - partial.0.soc;
    assert!(full_soc_drop > 0.0);
    assert!(
        (partial_soc_drop - full_soc_drop * 0.5).abs() < 1e-12,
        "SOC drop must follow the same fraction as export energy: full {full_soc_drop}, partial {partial_soc_drop}"
    );
    assert!(
        (partial.0.v2l_power_w - full.0.v2l_power_w * 0.5).abs() < 1e-9,
        "published V2L delivery must match the port"
    );
    assert_eq!(partial.1.electrical.switchover_unserved_w, 0.0);
}

#[test]
fn v2l_respects_soc_reserve_floor() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.5.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert_eq!(power, 0.0, "V2L must not discharge when SOC <= reserve");
}

/// Discharging toward the reserve must land ON the floor, not below it:
/// the step cap is the AC power the available DC energy can sustain, so
/// the pack draw (AC / efficiency) over the step consumes exactly the
/// energy above the floor. An AC-domain cap (available/dt without the
/// efficiency factor) draws (1/efficiency)x that from the pack and
/// undershoots the floor on every landing.
#[test]
fn v2l_discharge_lands_on_soc_reserve_floor() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.1.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.12.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // 1.2 kWh above the floor; a 5 kW request over 1 h far exceeds what
    // that energy sustains (~1.08 kW AC), so the energy cap binds.
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -5000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    assert!(
        ev.soc < 0.12,
        "the step must discharge toward the floor, got soc {}",
        ev.soc
    );
    assert!(
        ev.soc >= 0.1 - 1e-9,
        "V2L discharge must not undershoot the 0.1 reserve floor, got soc {}",
        ev.soc
    );
    assert!(
        ev.soc <= 0.1 + 1e-6,
        "the energy cap should land essentially on the floor, got soc {}",
        ev.soc
    );
}

/// The same floor-landing contract for V2G export -- the cap computation is
/// a separate copy in `compute_v2g_discharge`, so it needs its own pin.
#[test]
fn v2g_discharge_lands_on_soc_reserve_floor() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.22.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -5000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports)
        .expect("step");

    assert!(
        ev.soc < 0.22,
        "the step must discharge toward the floor, got soc {}",
        ev.soc
    );
    assert!(
        ev.soc >= 0.2 - 1e-9,
        "V2G discharge must not undershoot the 0.2 reserve floor, got soc {}",
        ev.soc
    );
    assert!(
        ev.soc <= 0.2 + 1e-6,
        "the energy cap should land essentially on the floor, got soc {}",
        ev.soc
    );
}

#[test]
fn v2l_respects_max_discharge_limit() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.1.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 2000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -10.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power >= -2000.0 - 1e-6,
        "V2L discharge must respect the 2 kW max_discharge_w limit, got {power}"
    );
}

#[test]
fn v2l_rejected_when_disabled() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), false.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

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
        "negative setpoint without V2L should be rejected"
    );
}

#[test]
fn v2l_does_not_export_to_grid() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.1.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert!(
        ports.electrical.generation_power_w < 0.0,
        "V2L discharge should appear in generation_power_w, got {}",
        ports.electrical.generation_power_w
    );
    assert!(
        ports.electrical.generation_power_w.abs() <= 3_000.0 + 10.0,
        "V2L must not exceed max_discharge_w={}, got {}",
        3.0,
        ports.electrical.generation_power_w.abs()
    );
    assert_eq!(
        ports.electrical.load_power_w, 0.0,
        "V2L discharge should not appear in load_power_w"
    );
}

// ── V2G tests ──────────────────────────────────────────────────

#[test]
fn v2g_allows_negative_power_when_enabled() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.3.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("V2G negative setpoint should be accepted");
}

#[test]
fn v2g_discharge_produces_negative_power() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports)
        .expect("step");
    let power = ev.telemetry().get("active_power_kw").unwrap_or(0.0);
    assert!(
        power < -0.1,
        "V2G should produce negative active_power_w, got {power}"
    );
}

#[test]
fn v2g_respects_soc_reserve() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.5.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -5000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports)
        .expect("step");
    let power = ev.telemetry().get("active_power_kw").unwrap_or(0.0);
    assert!(
        power.abs() < 0.01,
        "V2G must not discharge when SOC at reserve, got {power}"
    );
}

#[test]
fn v2g_disabled_by_default() {
    let config = ev_config(base_raw());
    let ev = Ev::new(config);
    assert!(!ev.v2g_enabled, "V2G should be disabled by default");
}

#[test]
fn v2g_respects_power_setpoint_min_soc_above_reserve() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.30.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -5000.0,
        reactive_power_var: None,
        min_soc: Some(0.35),
        max_soc: None,
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports)
        .expect("step");
    let power = ev.telemetry().get("active_power_kw").unwrap_or(0.0);
    assert!(
        power.abs() < 0.01,
        "V2G must not discharge when SOC=0.30 below power_setpoint_min_soc=0.35 (effective_floor=max(0.2, 0.35)=0.35), got {power}"
    );
}

#[test]
fn v2g_discharges_when_soc_above_power_setpoint_min_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.50.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -5000.0,
        reactive_power_var: None,
        min_soc: Some(0.35),
        max_soc: None,
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports)
        .expect("step");
    let power = ev.telemetry().get("active_power_kw").unwrap_or(0.0);
    assert!(
        power < -0.1,
        "V2G should discharge when SOC=0.50 above power_setpoint_min_soc=0.35, got {power}"
    );
}

#[test]
fn v2l_respects_power_setpoint_min_soc_above_reserve() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.25.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: Some(0.30),
        max_soc: None,
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports)
        .expect("step");
    let power = ev.telemetry().get("active_power_kw").unwrap_or(0.0);
    assert!(
        power.abs() < 0.01,
        "V2L must not discharge when SOC=0.25 below power_setpoint_min_soc=0.30, got {power}"
    );
}

#[test]
fn power_setpoint_max_soc_caps_charging() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.85.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 7.2000,
        reactive_power_var: None,
        min_soc: None,
        max_soc: Some(0.90),
    })
    .expect("setpoint");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports)
        .expect("step");
    let p_full = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        p_full < 7200.0,
        "charging should be capped near power_setpoint_max_soc=0.90, got {p_full}"
    );
}

// ── V2L/V2G Ready‑By deadline interlock tests ────────────────────

#[test]
fn v2l_discharge_stops_at_ready_by_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.9,
    })
    .unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert_eq!(
        power, 0.0,
        "V2L discharge must stop at ready_by_soc=0.9 when SOC=0.5 and v2l_soc_reserve=0.2"
    );
}

#[test]
fn v2l_discharge_proceeds_without_ready_by_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power < -1.0,
        "V2L discharge must proceed to v2l_soc_reserve=0.2 when ready_by_soc is unset, got {power}"
    );
}

#[test]
fn v2g_discharge_stops_at_ready_by_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.9,
    })
    .unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert_eq!(
        power, 0.0,
        "V2G discharge must stop at ready_by_soc=0.9 when SOC=0.5 and v2g_soc_reserve=0.2"
    );
}

#[test]
fn v2g_discharge_proceeds_without_ready_by_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power < -1.0,
        "V2G discharge must proceed to v2g_soc_reserve=0.2 when ready_by_soc is unset, got {power}"
    );
}

#[test]
fn ev_with_0700_deadline_refuses_discharge_below_90pct_at_2000() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.9,
    })
    .unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 20, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert_eq!(
        power, 0.0,
        "EV with 07:00 deadline at 90% SOC must not discharge below 90% at 20:00, \
         even with reserve=20%. Got {power}"
    );
}

#[test]
fn v2l_discharge_respects_deadline_flag_off_bypasses_interlock() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.discharge_respects_deadline = false;

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.9,
    })
    .unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power < -1.0,
        "V2L discharge with discharge_respects_deadline=false must proceed \
         to v2l_soc_reserve=0.2 even with ready_by_soc=0.9, got {power}"
    );
}

/// Unit test for the SOH→capacity feedback: once a capacity fade is in
/// effect, the day-boundary degradation update must keep
/// it (the fade is monotone non-decreasing; the reference model's capacity
/// layer never lets the capacity rise) and the usable pack capacity must
/// equal `rated · (1 − fade)`. Before the fix the EV held
/// `battery_capacity_j` constant at the rated value, so SOC arithmetic
/// ignored degradation entirely.
#[test]
fn daily_degradation_rescales_usable_capacity() {
    let mut ev = aged_ev(30);
    // Inject the fade the day-boundary update must preserve: 10 %, a state
    // a long-aged pack reaches, unreachable in 30 idle days.
    ev.degradation.capacity_fade = 0.10;
    // Cross one midnight at 5-minute steps so update_degradation's
    // day-boundary update runs on the injected state.
    let dt = Duration::from_secs(300);
    let mut env = sample_env();
    for _ in 0..288 {
        let mut ports = PortSlots::default();
        ev.step(&env, dt, &mut ports).unwrap();
        env.current_time += ChronoDuration::seconds(300);
    }

    let fade = ev.degradation.capacity_fade_fraction();
    assert!(
        (fade - 0.10).abs() < 1e-9,
        "the day-boundary update must preserve the injected fade (the fade \
         is monotone non-decreasing), got {fade}"
    );

    let expected = ev.battery_capacity_j_rated * (1.0 - fade) * capacity_derate_at(25.0);
    assert!(
        (ev.battery_capacity_j - expected).abs() < 1e-6,
        "usable capacity {} must equal rated·(1−fade)·derate = {expected}",
        ev.battery_capacity_j
    );
    // The runtime divisor must differ from the rated value -- otherwise SOC
    // arithmetic would still be using the undegraded capacity (the bug).
    assert!(
        (ev.battery_capacity_j - ev.battery_capacity_j_rated).abs() > 1e-6,
        "aged usable capacity {} must differ from rated {}",
        ev.battery_capacity_j,
        ev.battery_capacity_j
    );
}

/// Integration test for the runtime effect: a fixed-energy drive moves
/// SOC by `energy / usable_capacity`, i.e. it scales
/// as `1/SOH` relative to a fresh pack. Before the fix a fixed drive always
/// moved SOC by `energy / rated`, independent of the pack's aged state.
#[test]
fn fixed_drive_soc_swing_scales_with_degraded_capacity() {
    let drive_j = 6.0 * 3.6e6; // 6 kWh, in J (the signal's unit)

    // Fresh pack: SOH = 1, usable capacity = rated × derate (the packs sit
    // at the aged_ev fixture's pinned 25 °C).
    let mut fresh = aged_ev(0);
    fresh.soc = 0.9;
    let rated = fresh.battery_capacity_j_rated;
    let cap_fresh = fresh.battery_capacity_j;
    assert!((cap_fresh - rated * capacity_derate_at(25.0)).abs() < 1.0);
    let soc_before_fresh = fresh.soc;
    fresh
        .apply_control_unchecked(&ControlSignal::EvDrive { energy_j: drive_j })
        .unwrap();
    let swing_fresh = soc_before_fresh - fresh.soc;

    // Aged pack: SOH ≠ 1, usable capacity = rated·SOH·derate. The fade is
    // injected (10 %, a state a long-aged pack reaches; 40 idle days at
    // mid-SOC still floor at the nameplate state) and applied through the
    // same refresh the day-boundary update uses.
    let mut aged = aged_ev(40);
    aged.degradation.capacity_fade = 0.10;
    aged.refresh_usable_capacity();
    aged.soc = 0.9;
    let cap_aged = aged.battery_capacity_j;
    let soh = 1.0 - aged.degradation.capacity_fade_fraction();
    let soc_before_aged = aged.soc;
    aged.apply_control_unchecked(&ControlSignal::EvDrive { energy_j: drive_j })
        .unwrap();
    let swing_aged = soc_before_aged - aged.soc;

    // Each swing equals energy / usable_capacity (both J now).
    assert!(
        (swing_fresh - drive_j / cap_fresh).abs() < 1e-9,
        "fresh swing {swing_fresh} should equal energy/fresh-usable-capacity"
    );
    assert!(
        (swing_aged - drive_j / cap_aged).abs() < 1e-9,
        "aged swing {swing_aged} should equal energy/aged-usable-capacity"
    );

    // The scaling law: both packs share the pinned temperature, so the
    // derate cancels and the swing ratio equals 1/SOH exactly.
    let swing_ratio = swing_aged / swing_fresh;
    assert!(
        (swing_ratio - cap_fresh / cap_aged).abs() < 1e-9,
        "swing ratio {swing_ratio} must match the capacity ratio"
    );
    assert!(
        (swing_ratio - 1.0 / soh).abs() < 1e-9,
        "swing ratio {swing_ratio} must equal 1/SOH = {} (the shared \
         temperature derate cancels)",
        1.0 / soh
    );

    // Degradation must actually change the runtime SOC dynamics: the aged swing
    // differs measurably from what the rated (undegraded) divisor would give.
    assert!(
        (swing_aged - drive_j * 3.6e6 / rated).abs() > 1e-4,
        "aged swing {swing_aged} must differ from the buggy rated-based swing {}",
        drive_j * 3.6e6 / rated
    );
}

/// Checkpoint restore must recompute the degraded usable capacity from the
/// rated capacity (set by `init`) and the restored SOH -- mirroring
/// `Battery::load_state`. `battery_capacity_kwh_rated` is not serialized; it is
/// re-established by `init` before `load_state`. The source pack carries an
/// injected 10 % fade (a state a long-aged pack reaches); the restore must
/// reproduce its capacity from the restored fade alone.
#[test]
fn load_state_recomputes_degraded_capacity_from_rated_and_soh() {
    let mut source = aged_ev(40);
    source.degradation.capacity_fade = 0.10;
    source.refresh_usable_capacity();
    let saved = source.save_state().unwrap();

    let config = {
        let mut raw = base_raw();
        raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
        ev_config(raw)
    };
    let env = sample_env();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&saved).unwrap();

    assert!(
        (restored.battery_capacity_j - source.battery_capacity_j).abs() < 1e-12,
        "rated capacity must survive init across restore"
    );
    assert!(
        (restored.battery_capacity_j - source.battery_capacity_j).abs() < 1e-9,
        "restored usable capacity {} must match source {}",
        restored.battery_capacity_j,
        source.battery_capacity_j
    );
    let fade = restored.degradation.capacity_fade_fraction();
    assert!(
        (restored.battery_capacity_j
            - restored.battery_capacity_j_rated * (1.0 - fade) * capacity_derate_at(25.0))
        .abs()
            < 1e-6,
        "restored usable capacity must equal rated·(1−fade)·derate (the \
         restored 25 °C pack temperature)"
    );
}

/// A site export ceiling limits only the grid-exported portion of V2G.
/// Discharge that serves already-committed household load remains available
/// even under strict zero-export.
#[test]
fn zero_site_export_allowance_preserves_v2g_discharge_to_local_load() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("V2G negative setpoint");
    ev.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
        max_ac_export_w: 0.0,
        ..Default::default()
    })
    .expect("zero site allowance");

    let mut ports = PortSlots::default();
    ports.electrical.load_power_w = 2000.0;
    ev.step(&env, Duration::minutes(15), &mut ports)
        .expect("capped step");

    assert_eq!(
        ports.electrical.net_active_w(),
        0.0,
        "the EV should serve the whole 2 kW local load without exporting"
    );
}

/// The coordinator's ZIP-adjusted local net bounds the V2G discharge to the
/// metered load: with a zero site allowance the pack serves the supplied
/// local net (1.8 kW), not the raw 2 kW port load, so the residual import
/// is exactly the ZIP gap.
#[test]
fn local_net_bounds_v2g_discharge_to_the_metred_load() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("V2G negative setpoint");
    ev.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
        max_ac_export_w: 0.0,
        local_net_w: Some(1800.0),
        ..Default::default()
    })
    .expect("zero site allowance");

    let mut ports = PortSlots::default();
    ports.electrical.load_power_w = 2000.0;
    ev.step(&env, Duration::minutes(15), &mut ports)
        .expect("capped step");

    assert!(
        (ports.electrical.net_active_w() - 200.0).abs() < 1e-6,
        "the discharge is bounded by the 1.8 kW local net, leaving the raw \
         2 kW load's 200 W ZIP gap as import: {}",
        ports.electrical.net_active_w()
    );
}

/// The coordinated site pipeline's export allowance caps a V2G discharge:
/// with a zero allowance the pack must not export even under a full
/// discharge setpoint, while the persistent leg rating stays untouched.
#[test]
fn site_export_allowance_caps_v2g_export() {
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -4000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("V2G negative setpoint");

    ev.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
        max_ac_export_w: 0.0,
        ..Default::default()
    })
    .expect("zero site allowance");

    let mut capped = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut capped)
        .expect("capped step");
    assert_eq!(
        capped.electrical.net_active_w(),
        0.0,
        "a zero site allowance must block V2G export"
    );

    // The allowance applies to one step only, so the following step exports
    // again under the persistent leg rating without another coordinator write.
    let mut resumed = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut resumed)
        .expect("resumed step");
    assert!(
        resumed.electrical.net_active_w() < -1000.0,
        "the uncapped leg must export under the persistent rating: {}",
        resumed.electrical.net_active_w()
    );
}
