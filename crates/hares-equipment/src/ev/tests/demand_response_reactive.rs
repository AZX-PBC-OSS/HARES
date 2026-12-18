use super::*;

// ── DemandResponse tests ──────────────────────────────────────────

#[test]
fn ev_dr_grid_emergency_sheds_charging() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .expect("DemandResponse signal should be accepted by EV");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    assert_eq!(ev.telemetry().get("active_power_kw"), Some(0.0));
    assert_eq!(ev.telemetry().get("dr_level"), Some(4.0));
}

#[test]
fn ev_dr_critical_reduces_charging_power() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let max_allowed = ev.rated_power_w * 0.25;

    ev.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Critical,
        duration_s: Some(3600.0),
    })
    .expect("DemandResponse signal should be accepted by EV");

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let power = ev
        .telemetry()
        .get("active_power_kw")
        .expect("active_power_w missing from telemetry");
    assert!(
        power <= max_allowed,
        "Critical DR power {:.3} kW exceeds 25% of rated {:.3} kW",
        power,
        max_allowed
    );
    assert!(power > 0.0, "Critical DR should still allow some charging");
    assert_eq!(ev.telemetry().get("dr_level"), Some(3.0));
}

#[test]
fn ev_dr_timer_reverts_to_normal_after_duration() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::High,
        duration_s: Some(120.0),
    })
    .expect("DemandResponse signal should be accepted");

    // The duration is the timestep's clock: 120 s at 60 s steps is the
    // two named steps the event sheds, and no more.
    for _ in 0..2 {
        ev.update_control(&env);
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
        assert_eq!(
            ev.telemetry().get("dr_power_fraction"),
            Some(0.5),
            "the event's two named steps stay shed"
        );
    }

    // The step after the event: DR has reverted to Normal and charging
    // returns to full power.
    ev.update_control(&env);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();

    let power = ev
        .telemetry()
        .get("active_power_kw")
        .expect("active_power_w missing from telemetry");
    assert_eq!(ev.telemetry().get("dr_power_fraction"), Some(1.0));
    assert_eq!(ev.telemetry().get("dr_level"), Some(0.0));
    assert!(
        power >= ev.rated_power_w * 0.5,
        "post-timer power should be near full rated (was {:.3} kW)",
        power
    );
}

/// The DR duration is the timestep's clock: a 4-step (240 s at 60 s)
/// GridEmergency sheds the four steps it names, not three. The timer
/// advances once per timestep at the step's end, so the step whose
/// interval the event covers is still shed.
#[test]
fn ev_dr_event_sheds_every_named_step() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: Some(240.0),
    })
    .expect("DemandResponse signal should be accepted");

    for step in 0..4 {
        ev.update_control(&env);
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
        assert_eq!(
            ev.telemetry().get("dr_power_fraction"),
            Some(0.0),
            "step {step}: the event's four named steps must all be shed"
        );
        assert_eq!(
            ev.telemetry().get("active_power_kw"),
            Some(0.0),
            "step {step}: the shed leaves no charging draw"
        );
    }

    ev.update_control(&env);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert_eq!(
        ev.telemetry().get("dr_power_fraction"),
        Some(1.0),
        "the event is over: the next step charges again"
    );
}

/// Default config (pf=1.0) emits Q == Some(0.0) and real power is
/// unchanged from pre-reactive-control behaviour (bit-identical).
#[test]
fn ev_default_config_emits_zero_reactive_power() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let q_co = ev
        .core_output()
        .flows
        .reactive_power_var
        .expect("REACTIVE cap implies Some");
    assert!(
        q_co.abs() < 1e-9,
        "default pf=1.0 should give Q≈0, got {q_co}"
    );
    let q_telem = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    approx_eq(q_telem, 0.0);
    assert_eq!(
        ev.descriptor().control_capabilities,
        ControlCapabilities::POWER_SETPOINT
            | ControlCapabilities::SOC_TARGET
            | ControlCapabilities::POWER_LIMIT
            | ControlCapabilities::EV_PLUG_IN
            | ControlCapabilities::EV_DRIVE
            | ControlCapabilities::EV_AWAY_CHARGE
            | ControlCapabilities::EV_SET_READY_BY
            | ControlCapabilities::DEMAND_RESPONSE
            | ControlCapabilities::REACTIVE_SETPOINT
            | ControlCapabilities::POWER_FACTOR_SETPOINT
            | ControlCapabilities::INVERTER_PRIORITY_MODE
    );
    assert!(
        ev.descriptor()
            .core_capabilities
            .contains(CoreCapabilities::REACTIVE)
    );
}

/// Default config real power is bit-identical to a config with pf=1.0
/// explicitly set (Rule R1: Q-only ZIP never touches real power).
#[test]
fn ev_default_real_power_bit_identical_to_pf_one() {
    let config_default = ev_config(base_raw());
    let mut raw_pf1 = base_raw();
    raw_pf1.insert(KEY_POWER_FACTOR.to_string(), 1.0.into());
    let config_pf1 = ev_config(raw_pf1);

    let env = sample_env();
    let mut ev_default = Ev::new(config_default.clone());
    ev_default.init(&config_default, &env).unwrap();
    let mut ev_pf1 = Ev::new(config_pf1.clone());
    ev_pf1.init(&config_pf1, &env).unwrap();

    let mut p_default = PortSlots::default();
    let mut p_pf1 = PortSlots::default();
    ev_default
        .step(&env, Duration::minutes(60), &mut p_default)
        .unwrap();
    ev_pf1
        .step(&env, Duration::minutes(60), &mut p_pf1)
        .unwrap();

    let p_def = ev_default.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    let p_pf1 = ev_pf1.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    assert!(
        (p_def - p_pf1).abs() < 1e-12,
        "real power must be bit-identical: default={p_def}, pf=1.0={p_pf1}"
    );
}

/// ReactiveSetpoint overrides baseline pf Q.
#[test]
fn ev_reactive_setpoint_overrides_baseline_q() {
    let mut raw = base_raw();
    raw.insert(KEY_POWER_FACTOR.to_string(), 0.9.into());
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 20000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    approx_eq(q, 1500.0);
}

/// PowerFactorSetpoint updates pf, zeros q_setpoint, and Q follows
/// the new pf baseline while charging.
#[test]
fn ev_power_factor_setpoint_zeros_q_setpoint_and_follows_baseline() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.q_setpoint_var = Some(2.0);
    ev.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();

    assert_eq!(ev.q_setpoint_var, None);
    approx_eq(ev.power_factor, 0.8);

    // Force charging via PowerSetpoint so P>0.
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    let tan_phi = 0.8_f64.acos().tan();
    let expected_q = p_w * tan_phi;
    assert!(
        (q - expected_q).abs() < 1e-9,
        "expected Q={expected_q} (P={p_w} × tan(acos(0.8))={tan_phi}), got {q}"
    );
    assert!(q > 0.0, "charging should yield Q>0 absorbing");
}

/// PowerSetpoint with reactive_power_var is accepted and applied.
#[test]
fn ev_power_setpoint_stores_reactive_q() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 20000.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: Some(750.0),
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    assert_eq!(ev.q_setpoint_var, Some(750.0));

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    approx_eq(q, 750.0);
}

/// A rejected PowerSetpoint must leave ALL control state unchanged: the
/// whole signal is validated before any mutation, so a negative active
/// power (rejected without v2l/v2g) must not arm the reactive override it
/// carried. Regression test for the partial-mutation bug where
/// `q_setpoint_var` was set before the negative-setpoint check.
#[test]
fn ev_rejected_power_setpoint_leaves_reactive_state_unchanged() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let pf_before = ev.power_factor;
    assert_eq!(ev.q_setpoint_var, None);
    assert_eq!(ev.power_setpoint_w, None);

    // Negative setpoint without v2l/v2g must be rejected in full.
    let err = ev
        .apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: Some(1.25),
            min_soc: None,
            max_soc: None,
        })
        .expect_err("negative PowerSetpoint without v2l/v2g must be rejected");
    assert!(
        err.to_string().contains("v2l_enabled or v2g_enabled"),
        "unexpected error: {err}"
    );

    assert_eq!(
        ev.q_setpoint_var, None,
        "rejected signal must not arm the var override"
    );
    assert_eq!(ev.power_setpoint_w, None);
    approx_eq(ev.power_factor, pf_before);
}

/// A commanded ReactiveSetpoint of exactly 0.0 is an absolute override: it
/// must force Q = 0 even though the pf < 1 baseline would otherwise produce
/// nonzero Q while charging (`Some(0.0)` is distinct from `None`).
#[test]
fn ev_reactive_setpoint_zero_forces_q_zero_over_pf_baseline() {
    let mut raw = base_raw();
    raw.insert(KEY_POWER_FACTOR.to_string(), 0.9.into());
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 20000.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // Charge so the pf = 0.9 baseline produces Q > 0.
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let baseline_q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    assert!(
        baseline_q > 0.0,
        "pf=0.9 charging baseline must produce Q>0, got {baseline_q}"
    );

    // Commanded zero must beat the baseline.
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 0.0 })
        .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    approx_eq(q, 0.0);
    approx_eq(ports.electrical.reactive_power_var, 0.0);
}

/// kVA clamp: when Q is commanded beyond the charger's capability,
/// Q is reduced but P is unchanged (active-power priority).
#[test]
fn ev_kva_clamp_curtails_reactive_not_active_power() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // Command 5 kW charge + 5 kvar reactive → S = sqrt(P²+25) > 5 kVA.
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3600.0,
        reactive_power_var: Some(5.0),
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let p = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    let q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();

    let s = ev.charger_capacity_va;
    let q_max = (s * s - p * p).max(0.0).sqrt();
    assert!(
        q.abs() <= q_max + 1e-9,
        "|Q|={} exceeds sqrt(S²−P²)={} with S={s}, P={p}",
        q.abs(),
        q_max
    );
    assert!(
        q.abs() < 5000.0 - 1e-6,
        "Q should be clamped below the commanded 5 kvar, got {q}"
    );
    assert!(p > 0.0, "P must be positive (charging)");
}

/// kVA clamp boundary: P and Q commanded so that S²−P² limits Q.
#[test]
fn ev_kva_clamp_reduces_q_to_charger_limit() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3600.0,
        reactive_power_var: Some(4.0),
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let p = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    let q = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();

    assert!(p > 0.0, "P must be positive (charging)");
    let s = ev.charger_capacity_va;
    let q_max = (s * s - p * p).max(0.0).sqrt();
    assert!(
        q.abs() <= q_max + 1e-9,
        "|Q|={} exceeds sqrt(S²−P²)={}",
        q.abs(),
        q_max
    );
    assert!(q.abs() < 4000.0 - 1e-6, "Q should be clamped, got {q}");
}

/// Charging (P>0) with pf<1 yields baseline Q>0 (absorbing vars);
/// V2G discharge (P<0) yields baseline Q<0 (supplying vars).
#[test]
fn ev_charging_vs_v2g_discharge_signs() {
    let mut raw = base_raw();
    raw.insert(KEY_POWER_FACTOR.to_string(), 0.9.into());
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 20000.0.into());
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);

    // Charging
    let mut ev_charge = Ev::new(config.clone());
    let env = sample_env();
    ev_charge.init(&config, &env).unwrap();
    ev_charge
        .apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
    let mut ports = PortSlots::default();
    ev_charge
        .step(&env, Duration::minutes(15), &mut ports)
        .unwrap();
    let q_charge = ev_charge.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    let p_charge = ev_charge.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    assert!(p_charge > 0.0, "charging P>0");
    assert!(
        q_charge > 0.0,
        "charging should yield Q>0 absorbing, got {q_charge}"
    );
    let expected_q = p_charge * (0.9_f64.acos().tan());
    assert!(
        (q_charge - expected_q).abs() < 1e-9,
        "expected Q={expected_q}, got {q_charge}"
    );

    // V2G discharge
    let mut ev_discharge = Ev::new(config.clone());
    ev_discharge.init(&config, &env).unwrap();
    ev_discharge
        .apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
    let mut ports = PortSlots::default();
    ev_discharge
        .step(&env, Duration::minutes(15), &mut ports)
        .unwrap();
    let q_discharge = ev_discharge
        .telemetry()
        .get(tk::REACTIVE_POWER_KVAR)
        .unwrap();
    let p_discharge = ev_discharge.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    assert!(p_discharge < 0.0, "discharging P<0");
    assert!(
        q_discharge < 0.0,
        "V2G discharge should yield Q<0 supplying, got {q_discharge}"
    );
    let expected_q = p_discharge * (0.9_f64.acos().tan());
    assert!(
        (q_discharge - expected_q).abs() < 1e-9,
        "expected Q={expected_q}, got {q_discharge}"
    );
}

/// Port Q, CoreOutput Q, and telemetry Q are the same signed value.
#[test]
fn ev_port_core_output_telemetry_reactive_consistent() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 20000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 1.2 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let q_co = ev
        .core_output()
        .flows
        .reactive_power_var
        .expect("REACTIVE cap → Some");
    let q_telem = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    let q_port = ports.electrical.reactive_power_var;

    approx_eq(q_co, q_telem);
    approx_eq(q_telem, q_port);
}

/// validate_core_contract passes after a step with reactive power.
#[test]
fn ev_validate_core_contract_passes_with_reactive() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGER_CAPACITY_VA.to_string(), 20000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 500.0 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    hares_types::validate_core_contract(ev.descriptor(), ev.core_output(), &mut Vec::new())
        .expect("core contract should pass with REACTIVE cap + Some(Q)");
}

/// Checkpoint round-trip preserves q_setpoint_var and power_factor.
#[test]
fn ev_checkpoint_preserves_reactive_state() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.85 })
        .unwrap();
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 1.5 })
        .unwrap();

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    assert_eq!(restored.q_setpoint_var, Some(1.5));
    approx_eq(restored.power_factor, 0.85);

    // Double round-trip: bytes identical.
    assert_eq!(state, restored.save_state().unwrap());
}

/// Unplugged (Disconnected) → Q = 0 and CoreOutput Some(0.0).
#[test]
fn ev_unplugged_produces_zero_reactive() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    // Even with a q_setpoint commanded, Q must be 0 when unplugged
    // (contactor open -- no grid connection).
    ev.q_setpoint_var = Some(2.0);

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let q_telem = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    approx_eq(q_telem, 0.0);
    let q_co = ev
        .core_output()
        .flows
        .reactive_power_var
        .expect("REACTIVE cap → Some even when 0");
    approx_eq(q_co, 0.0);
    approx_eq(ports.electrical.reactive_power_var, 0.0);
}

/// Grid outage (de-energized bus): the home EVSE is dead -- charging and the
/// battery heater stop, SOC holds, and no vars are produced. An islanded
/// home (backup source holding the bus at nominal) can keep charging from
/// the on-site source.
#[test]
fn grid_outage_stops_home_charging_and_islanded_bus_allows_it() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // Baseline: charges at home.
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(ports.electrical.load_power_w > 0.0, "baseline charging");
    let soc_after_baseline = ev.telemetry().get(tk::SOC).unwrap();

    // Utility outage, no backup: no draw, no vars, SOC unchanged.
    let mut env_outage = sample_env();
    env_outage.grid.voltage_pu = 0.0;
    ports.zero();
    ev.step(&env_outage, Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(ports.electrical.load_power_w, 0.0);
    assert_eq!(ports.electrical.reactive_power_var, 0.0);
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
    assert!(
        (ev.telemetry().get(tk::SOC).unwrap() - soc_after_baseline).abs() < 1e-12,
        "SOC must not change while the EVSE is dead"
    );

    // Islanded: bus energized by a backup source → charging resumes,
    // clamped to the visible surplus (the on-site source's generation
    // beyond the loads already on the bus): the EVSE rating exceeds it,
    // so the draw is the surplus, not the rating.
    let mut env_islanded = sample_env();
    env_islanded.grid.voltage_pu = 0.0;
    env_islanded.grid.island_bus_voltage_pu = Some(1.0);
    ports.zero();
    ports.electrical.generation_power_w = -5000.0;
    ev.step(&env_islanded, Duration::minutes(15), &mut ports)
        .unwrap();
    assert!(
        ports.electrical.load_power_w > 0.0,
        "islanded bus allows charging from the on-site source"
    );
    assert!(
        (ports.electrical.load_power_w - 5000.0).abs() <= 1e-6,
        "islanded charging clamps to the visible surplus, drew {} W",
        ports.electrical.load_power_w
    );
}

/// An EV in V2L/V2G discharge is a source: its discharge is NOT gated by a
/// dead bus, and while discharging it reports island-source availability so
/// the dwelling can hold the bus energized.
#[test]
fn v2l_discharge_not_gated_by_outage_and_counts_as_island_source() {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    assert!(
        !ev.island_source_available(),
        "a plugged-in EV that is not discharging cannot island the home"
    );

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    // Utility outage with a dead bus: discharge continues -- the EV is the
    // source.
    let mut env_outage = sample_env();
    env_outage.grid.voltage_pu = 0.0;
    let mut ports = PortSlots::default();
    ev.step(&env_outage, Duration::minutes(15), &mut ports)
        .unwrap();
    let power = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    assert!(
        power < 0.0,
        "V2L discharge must not be gated by the outage, got {power}"
    );
    assert!(
        ev.island_source_available(),
        "a discharging EV reports island-source availability"
    );
}
