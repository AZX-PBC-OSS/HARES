use super::*;

// ── Control signal invariant tests ────────────────────────────────

#[test]
fn ev_plug_in_disconnected_produces_zero_power() {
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
}

#[test]
fn ev_plug_in_home_with_soc_target_charges() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(ev.telemetry().get("active_power_kw").unwrap() > 0.0);
}

#[test]
fn ev_drive_reduces_soc() {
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

    let soc_before = ev.soc;
    ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 10.0 * 3.6e6,
    })
    .unwrap();

    // The drive debits against the usable capacity -- rated scaled by the
    // reversible temperature derate at the pack's temperature (the
    // unpinned config initializes at the 10 °C ambient).
    let expected_drop = 10.0 / (60.0 * capacity_derate_at(10.0));
    assert!(
        (ev.soc - (soc_before - expected_drop)).abs() < 1e-9,
        "SOC should drop by ~{expected_drop}, got {}",
        soc_before - ev.soc
    );
}

/// Drive energy heats the pack at its equivalent discharge current
/// through the same shared I²R solve -- the drive-side instance of the
/// loss-attribution rule. The `EvDrive` kWh is consumed by the next step
/// as an equivalent power through the pack electrical model. UA pinned to
/// 0 with the pack at ambient so the entire temperature rise is the
/// drive's I²R: a regression that drops the pending-drive consumption (or
/// zeroes its heat) leaves the pack exactly at ambient and fails here.
/// Material for the cold-charge contract: at the post-alignment day-scale
/// time constant, most of a commute's heat is still in the pack at the
/// charge-window start -- single-digit kelvin on the 0--10 °C derate ramp.
#[test]
fn drive_energy_heats_the_pack_at_its_equivalent_discharge_current() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.9.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env(); // ambient 10 °C -- equal to the pinned pack temperature
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let temp_before = ev.battery_temp_c;
    // 15 kWh in joules.
    ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: 15.0 * 3.6e6,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    // Oracle: the same shared solve, on the drive's equivalent discharge
    // power at the post-debit SOC's OCV. The SOC debit happened at signal
    // time and the disconnected step nets zero, so production's solve saw
    // exactly this (SOC, power) pair.
    // The drive's equivalent discharge power: 15 kWh over the 15-min
    // step = 60000 W.
    let drive_dc_w = 15.0 * 3.6e6 / 900.0;
    let expected_ohmic = ev
        .pack_electrical()
        .solve(ev.ocv_table.voltage_at_soc(ev.soc), -drive_dc_w)
        .ohmic_loss_w;
    let expected_rise = expected_ohmic * 900.0 / ev.thermal_mass_j_per_k;
    let rise = ev.battery_temp_c - temp_before;
    assert!(
        (rise - expected_rise).abs() < 1e-9,
        "the drive's temperature rise must equal its I2R·dt/C = {expected_rise} K \
         (I2R {expected_ohmic} W over 900 s into {} J/K), got {rise} K",
        ev.thermal_mass_j_per_k
    );
    assert!(
        rise > 0.1,
        "a 15 kWh drive must warm the pack measurably through its equivalent \
         discharge current (expected ~{expected_rise} K), got {rise} K -- the pending-drive \
         I2R mechanism is not reaching the thermal equation"
    );
}

#[test]
fn ev_drive_while_home_plugged_in_rejected() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let err = ev
        .apply_control_unchecked(&ControlSignal::EvDrive {
            energy_j: 5.0 * 3.6e6,
        })
        .unwrap_err();
    assert!(err.to_string().contains("Disconnected"));
}

#[test]
fn ev_drive_while_away_plugged_in_rejected() {
    let config = ev_config(base_raw());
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

    let err = ev
        .apply_control_unchecked(&ControlSignal::EvDrive {
            energy_j: 5.0 * 3.6e6,
        })
        .unwrap_err();
    assert!(err.to_string().contains("Disconnected"));
}

/// Hypothesis: `EvDrive` with negative kWh bypasses the handler's overdraw
/// guard (`kwh > available_j` is false for any negative value), so the SOC
/// arithmetic `soc - kwh / battery_capacity_j` runs with a negated term and
/// *raises* SOC -- energy from nowhere. The equipment's direct control surface
/// (`apply_control_unchecked`, a public trait method) performs no payload
/// validation of its own. Physical invariant: a drive command must never
/// increase SOC, whether the signal is accepted or rejected.
#[test]
fn ev_drive_negative_kwh_must_not_increase_soc() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    let soc_before = ev.telemetry().get("soc").unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let _ = ev.apply_control_unchecked(&ControlSignal::EvDrive { energy_j: -5.0 });

    // Observe through a step while Disconnected (thermal drift only; the
    // step never touches SOC) so telemetry reflects post-drive state.
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let soc_after = ev.telemetry().get("soc").unwrap();
    assert!(
        soc_after <= soc_before + 1e-12,
        "negative drive kWh created energy from nowhere: SOC rose from {soc_before} to {soc_after}"
    );
    assert!(
        soc_after.is_finite() && (0.0..=1.0).contains(&soc_after),
        "SOC must stay finite and within [0, 1], got {soc_after}"
    );
}

/// Hypothesis: `EvDrive` with NaN kWh slips past the `kwh > available_j`
/// guard (NaN compares false against everything) and
/// `(soc - NaN / capacity).clamp(0.0, 1.0)` propagates NaN (f64::clamp
/// returns NaN unchanged), permanently poisoning SOC. Manifestations: in
/// debug builds the next step panics in `Telemetry::set` (non-finite SOC);
/// in plain release builds telemetry silently freezes at the last finite
/// SOC while the taper math `(soc_limit - NaN).max(0.0)` collapses to 0 kW,
/// permanently disabling charging of a plugged-in EV below target.
/// Physical invariants: SOC stays finite and within [0, 1]; a plugged-in EV
/// below its target keeps drawing charge power.
#[test]
fn ev_drive_nan_kwh_must_not_poison_soc_or_power() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let _ = ev.apply_control_unchecked(&ControlSignal::EvDrive { energy_j: f64::NAN });

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let soc = ev.telemetry().get("soc").unwrap();
    assert!(
        soc.is_finite() && (0.0..=1.0).contains(&soc),
        "NaN drive kWh poisoned SOC: got {soc}"
    );

    // The poison must not leak into the power path either: plug back in at
    // home and step -- a healthy EV at 20% SOC with no setpoint must charge.
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::HomePluggedIn,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    let soc = ev.telemetry().get("soc").unwrap();
    assert!(
        soc.is_finite() && (0.0..=1.0).contains(&soc),
        "SOC must remain finite after a charging step, got {soc}"
    );
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power.is_finite() && power > 0.0,
        "NaN-poisoned SOC silently disabled charging: plugged-in EV below \
         target draws {power} kW (healthy config draws ~7.2 kW)"
    );
}

/// Hypothesis: the EvDrive overdraw guard `kwh > available_j` is one-sided.
/// Positive infinity is rejected (it exceeds available energy), but negative
/// infinity passes (it is never greater than a finite bound) and
/// `(soc - (-inf) / capacity).clamp(0.0, 1.0)` evaluates to exactly 1.0 -- a
/// free full charge from negative-infinite "driving". Physical invariant: a
/// drive command must never increase SOC.
#[test]
fn ev_drive_infinite_kwh_must_not_create_energy() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    let soc_before = ev.telemetry().get("soc").unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    // Positive infinity: the available-energy guard must reject it outright.
    let result = ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: f64::INFINITY,
    });
    assert!(
        result.is_err(),
        "+inf drive kWh must be rejected by the available-energy guard"
    );
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let soc = ev.telemetry().get("soc").unwrap();
    assert!(
        (soc - soc_before).abs() < 1e-12,
        "rejected +inf drive must leave SOC unchanged, got {soc} (was {soc_before})"
    );

    // Negative infinity: the same guard is blind to it -- SOC must not rise.
    let _ = ev.apply_control_unchecked(&ControlSignal::EvDrive {
        energy_j: f64::NEG_INFINITY,
    });
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let soc = ev.telemetry().get("soc").unwrap();
    assert!(
        soc <= soc_before + 1e-12,
        "-inf drive kWh created a free full charge: SOC rose from {soc_before} to {soc}"
    );
}

#[test]
fn ev_away_charge_increases_soc_no_residential_power() {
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
    ev.apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 7200.0 })
        .unwrap();

    let soc_before = ev.soc;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();

    assert!(
        ev.soc > soc_before,
        "SOC should increase from away charging"
    );
    assert_eq!(
        ev.telemetry().get("active_power_kw"),
        Some(0.0),
        "residential power should be 0 during away charging"
    );
    assert_eq!(ports.electrical.load_power_w, 0.0);
}

#[test]
fn ev_away_charge_while_home_rejected() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let err = ev
        .apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 7200.0 })
        .unwrap_err();
    assert!(err.to_string().contains("AwayPluggedIn"));
}

#[test]
fn ev_away_charge_while_disconnected_rejected() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();

    let err = ev
        .apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 7200.0 })
        .unwrap_err();
    assert!(err.to_string().contains("AwayPluggedIn"));
}

#[test]
fn ev_plug_in_home_to_away_rejected() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let err = ev
        .apply_control_unchecked(&ControlSignal::EvPlugIn {
            state: EvConnectionState::AwayPluggedIn,
        })
        .unwrap_err();
    assert!(err.to_string().contains("disconnect first"));
}

// ── BMS ready-by scheduling tests ─────────────────────────────────

#[test]
fn bms_default_charges_to_soc_max() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // No actor controls, just step many times
    for _ in 0..500 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(5), &mut ports).unwrap();
    }

    assert!(
        ev.soc >= ev.ready_soc - 0.01,
        "BMS should charge to ready_soc (default=soc_max), got {}",
        ev.soc
    );
}

#[test]
fn bms_custom_ready_soc_stops_at_target() {
    let mut raw = base_raw();
    raw.insert(KEY_READY_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    for _ in 0..500 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(5), &mut ports).unwrap();
    }

    assert!(
        ev.soc <= 0.81,
        "BMS should stop at ready_soc=0.8, got {}",
        ev.soc
    );
}

#[test]
fn soc_target_overrides_bms_ready_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_READY_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.6,
        min_soc: None,
        max_soc: Some(0.6),
    })
    .unwrap();

    for _ in 0..500 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(5), &mut ports).unwrap();
    }

    assert!(
        ev.soc <= 0.61,
        "actor SOCTarget should override BMS ready_soc, got {}",
        ev.soc
    );
}

#[test]
fn soc_target_can_raise_above_ready_soc() {
    let mut raw = base_raw();
    raw.insert(KEY_READY_SOC.to_string(), 0.8.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 1.0,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    for _ in 0..500 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(5), &mut ports).unwrap();
    }

    assert!(
        ev.soc >= 0.99,
        "actor SOCTarget=1.0 should raise above BMS ready_soc=0.8, got {}",
        ev.soc
    );
}

#[test]
fn power_setpoint_zero_suppresses_charging() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let soc_before = ev.soc;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    assert_eq!(
        ev.soc, soc_before,
        "PowerSetpoint=0 should suppress charging"
    );
}

#[test]
fn ev_set_ready_by_delays_then_charges() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.8,
    })
    .unwrap();

    // Step at 18:00 -- deadline reads as tomorrow 7:00 (13 h out): the
    // deficit paces a proportional trickle, not the bang-bang zero.
    env.current_time = dt(2026, 1, 1, 18, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power_early = ev.telemetry().get("active_power_kw").unwrap();
    {
        let deficit_j = (0.8 - 0.3) * ev.battery_capacity_j;
        let eta = ev.charging_efficiency.max(0.01);
        let expected_w = (deficit_j / (13.0 * 3600.0) / eta).min(7200.0);
        assert!(
            (power_early - expected_w).abs() < expected_w * 1e-3,
            "a 13-hour deadline with a 0.5-pack deficit must pace a trickle \
             (~{expected_w} W), got {power_early} W"
        );
    }

    // Step at 5:00 -- should be charging (close to deadline)
    ev.soc = 0.3;
    env.current_time = dt(2026, 1, 2, 5, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power_late = ev.telemetry().get("active_power_kw").unwrap();

    assert!(
        power_late > 0.0,
        "BMS should be charging close to deadline: the 2-hour window needs \
         more than rated, so the pace is the rated power"
    );
}

/// The ready-by pace reads the civil clock: at 03:00 standard the deadline
/// is four hours out; a +1 h DST offset makes it 04:00 civil, three hours
/// out, so the same deficit paces 4/3 higher.
#[test]
fn civil_time_paces_ready_by_deadline() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.75.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.8,
    })
    .unwrap();

    let step_power_w = |ev: &mut Ev, env: &mut EnvironmentState| -> f64 {
        let mut ports = PortSlots::default();
        ev.step(env, Duration::minutes(15), &mut ports).unwrap();
        ev.telemetry().get("active_power_kw").unwrap()
    };

    env.current_time = dt(2026, 1, 1, 3, 0, 0);
    env.dst_offset_secs = 0;
    let standard_w = step_power_w(&mut ev, &mut env);

    // Reset the deficit so both paces are computed from the same SOC.
    ev.soc = 0.75;
    env.dst_offset_secs = 3600;
    let civil_w = step_power_w(&mut ev, &mut env);

    let expected_ratio = 4.0 / 3.0;
    assert!(
        (civil_w / standard_w - expected_ratio).abs() < 0.01,
        "the +1 h civil clock shortens the deadline by an hour and must raise \
         the pace by 4/3: standard={standard_w} W, civil={civil_w} W"
    );
}

#[test]
fn ev_set_ready_by_tight_deadline_charges_immediately() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.1.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.9,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(power > 0.0, "tight deadline should charge immediately");
}

#[test]
fn ev_set_ready_by_cleared_on_disconnect() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.8,
    })
    .unwrap();
    assert!(ev.ready_by_hour.is_some());

    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    assert!(ev.ready_by_hour.is_none());
    assert!(ev.ready_by_soc.is_none());
    // Disconnect ends the charging session: actor-writable setpoints and
    // targets must not survive the plug cycle.
    assert!(ev.power_setpoint_w.is_none());
    assert!(ev.soc_target.is_none());
}

/// A fresh `SOCTarget` must supersede a latched zero-power hold: without
/// the clear in the `SOCTarget` arm, `compute_charging_power_w` keeps
/// consulting the stale `power_setpoint_w` first and a strategy going
/// idle → active would trade "always charges" for "never charges".
#[test]
fn soc_target_clears_latched_zero_power_hold() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // An idle window latches the hold …
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    assert_eq!(ev.soc, 0.2, "hold must suppress charging");

    // … then the strategy's window opens and it dispatches a target.
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    assert!(
        ev.soc > 0.2,
        "a fresh SOCTarget must clear the prior hold and charge, got soc {}",
        ev.soc
    );
}

/// The same hold-clearing rule for `EvSetReadyBy`: a ready-by target means
/// "charge toward this by departure", which a latched hold would veto.
#[test]
fn ready_by_clears_latched_zero_power_hold() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    // Tight deadline (2:00) at 22:00 -- the BMS must charge immediately.
    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.9,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(
        ev.soc > 0.3,
        "a fresh EvSetReadyBy must clear the prior hold and charge, got soc {}",
        ev.soc
    );
}

/// The deadline-guarantee exception to the hold: with a ready-by deadline
/// latched and urgent, a zero-power hold dispatched *after* the ready-by
/// (the composer's target-then-rate order means a later idle step's hold
/// lands on top of an earlier `EvSetReadyBy`) must not veto charging --
/// `compute_charging_power_w` raises the request to the BMS's
/// deadline-required power (`requested = bms_power.max(requested)`), so a
/// soft hold never strands the driver. This is the one scenario where an
/// idling strategy legitimately still charges.
#[test]
fn urgent_ready_by_deadline_charges_through_latched_hold() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    // Ready-by first: 0.3 -> 0.9 on a 7.2 kW charger needs 5 h against a
    // 4 h deadline (22:00 -> 02:00), so the BMS must charge immediately.
    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.9,
    })
    .unwrap();
    // … then a later idle step latches the hold on top of it.
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(
        ev.soc > 0.3,
        "an urgent ready-by deadline must charge through a latched zero-power hold, got soc {}",
        ev.soc
    );
}

/// A hold latched at checkpoint time must survive an equipment checkpoint
/// round-trip: the v4 checkpoint carries `power_setpoint_w`/`soc_target`,
/// and a field dropped on save or restore would silently resurrect the
/// charge-to-full BMS default after every restart -- the exact symptom the
/// explicit-hold contract exists to prevent, resurfacing only in
/// checkpoint-restart runs where no actor re-dispatch is between restore
/// and the next step.
#[test]
fn latched_hold_and_target_survive_equipment_checkpoint_round_trip() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.4.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // An idle window latches the hold; an earlier strategy step latched a
    // target below the BMS default.
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.7,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();
    // No field dropped on re-save: a silent schema regression shows up as a
    // byte difference, not a default silently standing in.
    assert_eq!(
        state,
        restored.save_state().unwrap(),
        "checkpoint round-trip must preserve the latched hold/target bytes"
    );

    // The restored EV must still be held: charging stays suppressed.
    let soc_before = restored.soc;
    let mut ports = PortSlots::default();
    restored
        .step(&env, Duration::minutes(60), &mut ports)
        .unwrap();
    assert_eq!(
        restored.soc, soc_before,
        "a hold latched before the checkpoint must still suppress charging after restore, \
         got soc {soc_before} → {}",
        restored.soc
    );

    // …and the restored state is live: a fresh target supersedes the hold.
    restored
        .apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.9,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
    let mut ports = PortSlots::default();
    restored
        .step(&env, Duration::minutes(60), &mut ports)
        .unwrap();
    assert!(
        restored.soc > soc_before,
        "a fresh target on the restored EV must charge (the hold-clear must have been \
         restored too), got soc stuck at {}",
        restored.soc
    );
}

/// The range-anxiety override dispatches `SOCTarget{band}` -- no rate -- so
/// the `SOCTarget` arm's hold-clear leaves the BMS in full control
/// (`requested = bms_power` on the no-setpoint branch). The BMS's deadline
/// pacing computes its deficit against `soc_target.or(ready_by_soc)` -- the
/// override's band target shadows the ready-by's own -- so a maximally
/// urgent ready-by deadline (42 kWh needed, 1 h left) recomputes its
/// deficit against the band (6 kWh ≈ 0.93 h < 1 h "plenty of time") and
/// commands zero: the urgent deadline charges nothing, and the override's
/// minimal top-up never flows either. Contrast
/// `urgent_ready_by_deadline_charges_through_latched_hold`, where the
/// latched HOLD leaves `soc_target` unset and the deadline charges -- the
/// override's target, not the hold, is what silences it.
#[test]
fn band_soc_target_must_not_veto_urgent_ready_by_charging() {
    // Phase A (precondition): the deadline alone charges -- 0.2 → 0.9 needs
    // 42 kWh against a 1 h deadline, so the BMS is maximally urgent.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw.clone());
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 23.0,
        target_soc: 0.9,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(
        ev.soc > 0.2,
        "precondition: an urgent ready-by deadline (0.9 by 23:00, 42 kWh needed, 1 h \
         left) must charge, got soc {}",
        ev.soc
    );

    // Phase B (with range-anxiety SOCTarget): the same session, with the range-anxiety
    // override's minimal-charge dispatch (SOCTarget at the band) landing on
    // top of the latched deadline. The override exists to protect a short
    // driver and fires precisely when time is short; the deadline is
    // unmet and urgent. Charging must continue -- instead the band target
    // shadows the deadline's deficit basis and the BMS paces to zero.
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();
    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 23.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.3, // the band: (30 mi + 20 mi) × 0.3 kWh/mi / 60 kWh
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(
        ev.soc > 0.2,
        "an urgent ready-by deadline must keep charging when the range-anxiety override's \
         band target lands on top of it -- the override tops up minimally toward the band \
         and the deadline still needs 42 kWh in 1 h -- instead the band target shadowed \
         the deadline's deficit basis and charging stopped: soc {}",
        ev.soc
    );
}

/// The same shadowing defect has a second branch: with SOC already above
/// the band target but below the deadline's departure target, the
/// `soc >= soc_limit` early return fired at the band and returned zero
/// before the deadline branch ever ran -- the deadline was vetoed by a
/// ceiling it was supposed to outrank. The effective destination while a
/// ready-by is latched is the max of the controller target and the
/// deadline's own, so the early return cannot stop charging short of the
/// departure SOC while it is still unmet.
#[test]
fn band_soc_target_ceiling_must_not_stop_charging_short_of_urgent_deadline() {
    // SOC 0.4 is above the band (0.3) but well short of the deadline's 0.9
    // departure target -- 30 kWh needed against a 1 h deadline, urgent.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.4.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 23.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.3, // the band: (30 mi + 20 mi) × 0.3 kWh/mi / 60 kWh
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(
        ev.soc > 0.4,
        "an urgent ready-by deadline must keep charging above the band target but short of \
         its own 0.9 departure target -- instead the band ceiling stopped charging at the \
         early return: soc {}",
        ev.soc
    );
}

/// The mirror direction of the band-veto fix: the effective destination
/// while a ready-by is latched is the max of the two targets, so a
/// controller target ABOVE the deadline's raises the destination -- the
/// deadline's lower departure target must not cap a higher configured
/// ceiling. SOC 0.7 is already above the deadline's 0.6 target; a
/// "deadline target always wins" rule would early-return zero here.
#[test]
fn controller_target_above_ready_by_raises_destination() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.7.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 23.0,
        target_soc: 0.6, // deadline already satisfied at SOC 0.7
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.95, // controller ceiling above the deadline's target
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!(
        ev.soc > 0.7,
        "a controller target (0.95) above the deadline's (0.6) must raise the destination -- \
         charging must continue past the satisfied deadline target: soc {}",
        ev.soc
    );
}

/// The ready-by pace is proportional: the average power that lands the
/// deficit at the deadline, clamped to the rated power. The pre-fix model
/// was bang-bang - full rated power only when the deficit could not land
/// in time, zero otherwise - so a pack that could coast to its deadline
/// charged at nothing for hours and then slammed to full rate at the
/// buffer boundary.
#[test]
fn ready_by_power_paces_proportionally_to_the_deadline() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // Deadline 8 hours out; the deficit is sized to need 2 hours at rated
    // power, so the paced power is rated * 2/8.
    let now = dt(2026, 1, 1, 10, 0, 0);
    ev.ready_by_hour = Some(18.0);
    ev.soc = 0.5;
    let soc_limit = 0.7;
    let deficit_j = (soc_limit - ev.soc) * ev.battery_capacity_j;
    let eta = ev.charging_efficiency.max(0.01);
    let expected = (deficit_j / (8.0 * 3600.0) / eta).min(7200.0);

    let paced = ev.bms_ready_by_power(now, 7200.0, soc_limit);
    assert!(
        (paced - expected).abs() < 1e-6,
        "an 8-hour deadline with a 2-hour deficit must pace at ~{expected} W, got {paced} W"
    );
}

/// A deadline in the past reads as tomorrow's (the ready-by departure
/// recurs daily), and the pre-fix ±1 h past-deadline grace window is
/// gone: a deadline half an hour past paces toward its next occurrence -
/// a trickle, not the grace's full rate.
#[test]
fn ready_by_power_paces_a_past_deadline_at_its_next_occurrence() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // Half an hour past the deadline (inside the old grace window),
    // deficit open: the pace reads the deadline as tomorrow's (23.5 h
    // out) - no grace rate.
    let now = dt(2026, 1, 1, 10, 0, 0);
    ev.ready_by_hour = Some(9.5);
    ev.soc = 0.5;
    let soc_limit = 0.7;
    let deficit_j = (soc_limit - ev.soc) * ev.battery_capacity_j;
    let eta = ev.charging_efficiency.max(0.01);
    let expected = (deficit_j / (23.5 * 3600.0) / eta).min(7200.0);

    let paced = ev.bms_ready_by_power(now, 7200.0, soc_limit);
    assert!(
        (paced - expected).abs() < 1e-6,
        "a past deadline must pace at its next occurrence (~{expected} W), got {paced} W"
    );
}

/// The witness of the lingering deadline: a latched ready-by whose
/// departure has passed keeps raising the charging destination above the
/// controller's target - the pack charges toward a departure that will
/// not happen. The driver's cancellation path is what must clear it; this
/// half holds the pre-clear state the clear releases.
#[test]
fn a_stale_deadline_keeps_the_pack_charging_past_its_departure() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.6.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    env.current_time = dt(2026, 1, 1, 7, 30, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0, // already past: a trip that did not happen
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.5, // the controller's own target is BELOW the SOC
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power > 0.0,
        "the stale deadline (target 0.9 over SOC 0.6) keeps the pack charging \
         for a departure that passed: power {power} kW"
    );
}

/// The clear releases the pack: the deadline gone, the controller's own
/// target governs the destination and the discharge floor loses the
/// deadline's contribution.
#[test]
fn ev_clear_ready_by_signal_clears_the_deadline() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.6.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    env.current_time = dt(2026, 1, 1, 7, 30, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.5,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    assert!(ev.ready_by_hour.is_some());

    ev.apply_control_unchecked(&ControlSignal::EvClearReadyBy)
        .unwrap();
    assert!(ev.ready_by_hour.is_none());
    assert!(ev.ready_by_soc.is_none());

    let mut ports = PortSlots::default();
    env.current_time = dt(2026, 1, 1, 7, 45, 0);
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power == 0.0,
        "with the deadline cleared the controller's target (0.5 below SOC) \
         must govern: no charging for a cancelled departure, got {power} kW"
    );
}

#[test]
fn disconnect_clears_latched_hold_for_away_charging() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // Home session leaves a hold and a target latched …
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    // … then the driver departs and later plugs into the away charger.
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

    let soc_before = ev.soc;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    assert!(
        ev.soc > soc_before,
        "disconnect must clear the home-session hold so away charging works, got soc {} → {}",
        soc_before,
        ev.soc
    );
}

#[test]
fn bms_paces_small_deficit_low_before_a_far_deadline() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.75.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.8,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 19, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    // Proportional pacing: a small deficit (0.05 of the pack) with 12 h
    // until the deadline paces a trickle, nowhere near the rated power.
    // (The channel's held values are SI watts, the house SI convention
    // for the legacy-named power keys.)
    let deficit_j = (0.8 - 0.75) * ev.battery_capacity_j;
    let eta = ev.charging_efficiency.max(0.01);
    let expected_w = (deficit_j / (12.0 * 3600.0) / eta).min(7200.0);
    assert!(
        (power - expected_w).abs() < expected_w * 1e-6,
        "a small deficit with a far deadline must pace low (~{expected_w} W), got {power}"
    );
    assert!(
        power < 1000.0,
        "the paced power must stay well under the rated power, got {power}"
    );
}

#[test]
fn already_at_target_produces_zero_power() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.9.into());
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
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert_eq!(
        power, 0.0,
        "already above target SOC should produce 0 power"
    );
}

#[test]
fn deadline_passed_charges_immediately() {
    // Deadline at the current hour (15:00 against a 15.0 ready-by): a past
    // or present deadline reads as tomorrow's (the ready-by departure
    // recurs daily), so the wrap puts the next occurrence 24 h out and the
    // proportional pace charges the open deficit over the day. This test
    // verifies that a "past" deadline still results in charging.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    // Deadline at exactly current hour -- triggers immediate charge
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 15.0,
        target_soc: 0.8,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 15, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(power > 0.0, "at deadline should charge immediately");
}

#[test]
fn negative_start_hour_charges_immediately() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.1.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.9,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(power > 0.0, "negative start_hour should charge immediately");
}

#[test]
fn power_limit_during_ready_by() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 7.0,
        target_soc: 0.8,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 2000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 2, 5, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power <= 2000.0 + 1e-6,
        "PowerLimit should constrain ready-by charging, got {power}"
    );
}

// ── ChargingPriority: deadline‑vs‑setpoint interaction tests ──────

/// With `DeadlineGuarantee` (the default), an urgent deadline overrides
/// a low external PowerSetpoint. The BMS raises power above the setpoint
/// to meet the departure SOC.
///
/// Setup: 60 kWh battery, 7.2 kW L2, SOC=0.2, target_soc=0.9,
/// departure in 2 h. The BMS needs ~6.5 h at full rate, so the deadline
/// is urgent. An external setpoint of 1.0 kW must be overridden.
#[test]
fn deadline_guarantee_raises_power_above_setpoint_when_urgent() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 1000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 0, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();

    assert!(
        power > 1.0,
        "DeadlineGuarantee should raise power above 1.0 kW setpoint when deadline is urgent, got {power}"
    );
    assert!(
        power > 5.0,
        "should be charging near full rate (~7.2 kW), got {power}"
    );
}

/// With `ExternalAuthority`, the same urgent deadline + low setpoint
/// scenario respects the external setpoint -- the BMS deadline logic is
/// bypassed. The external controller bears sole responsibility.
#[test]
fn external_authority_respects_setpoint_despite_urgent_deadline() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(
        KEY_CHARGING_PRIORITY.to_string(),
        "ExternalAuthority".into(),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(ev.charging_priority, ChargingPriority::ExternalAuthority);

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 1000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 0, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();

    assert!(
        (power - 1000.0).abs() < 1e-6,
        "ExternalAuthority should respect the 1.0 kW setpoint even with an urgent deadline, got {power}"
    );
}

/// The controller-vs-deadline destination fix (`target = max(controller,
/// deadline)` in `compute_charging_power_w`) is scoped by its own comment
/// to the default `DeadlineGuarantee` -- "under the default … the deadline
/// is the hard one". `ExternalAuthority` is the opposite contract: the
/// external controller bears sole responsibility and the BMS deadline
/// logic is not applied. The max() applies unconditionally, so a deadline
/// target *above* the controller's commanded destination raises the charge
/// destination under ExternalAuthority too -- the deadline logic the
/// priority promises not to apply now shapes the destination. A controller
/// commanding "toward 0.3 at 1 kW" with a stale 0.9 ready-by latched must
/// stop at 0.3; instead the pack rides to 0.9.
#[test]
fn external_authority_deadline_target_must_not_raise_controller_destination() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(
        KEY_CHARGING_PRIORITY.to_string(),
        "ExternalAuthority".into(),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(ev.charging_priority, ChargingPriority::ExternalAuthority);

    // The scheduling layer latched a ready-by deadline earlier in the
    // session; the controller then commands its own, lower destination and
    // rate (SOCTarget first -- clearing any hold -- then the rate).
    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 23.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.3,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 1000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    // Step ~23 h at 15 min. Under ExternalAuthority the pack must stop at
    // the controller's 0.3 destination; the deadline's 0.9 must not raise
    // it (deadline logic not applied), and nothing else may extend it.
    let mut ports = PortSlots::default();
    for step in 0..92 {
        env.current_time = dt(2026, 1, 1, 22, 0, 0) + ChronoDuration::minutes(15 * step);
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    }
    assert!(
        ev.soc <= 0.31,
        "under ExternalAuthority the controller's commanded destination (SOCTarget 0.3) \
         must govern -- the latched ready-by deadline's 0.9 target must not raise the \
         charge destination when the priority promises the deadline logic is not \
         applied: soc {}",
        ev.soc
    );
}

/// Companion to `external_authority_deadline_target_must_not_raise_controller_destination`:
/// that test commands a rate alongside the target, so the verbatim-setpoint
/// pacing path is what stops at the controller's destination. This one
/// commands the target WITHOUT a rate -- under `ExternalAuthority` with no
/// setpoint the BMS still paces (`requested = bms_power`), now against the
/// priority-scoped destination -- and the stale higher deadline target must
/// not raise that destination on this path either. Sensitive to the scoped
/// `max()` in `compute_charging_power_w` exactly as the sibling test is.
#[test]
fn external_authority_target_without_rate_paces_to_controller_destination() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(
        KEY_CHARGING_PRIORITY.to_string(),
        "ExternalAuthority".into(),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(ev.charging_priority, ChargingPriority::ExternalAuthority);

    // Stale ready-by deadline latched earlier; the controller commands a
    // destination only (SOCTarget first -- clearing any hold -- and no rate).
    env.current_time = dt(2026, 1, 1, 22, 0, 0);
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 23.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::SOCTarget {
        target_soc: 0.3,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    // Step 2 h at 15 min, staying inside the deadline window. The pack
    // must pace toward the controller's 0.3 and stop there -- not ride the
    // deadline's 0.9, and not stall at the start SOC.
    let mut ports = PortSlots::default();
    for step in 0..8 {
        env.current_time = dt(2026, 1, 1, 22, 0, 0) + ChronoDuration::minutes(15 * step);
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    }
    assert!(
        ev.soc > 0.25,
        "with no external setpoint the BMS must still pace toward the controller's \
         destination: soc {}",
        ev.soc
    );
    assert!(
        ev.soc <= 0.31,
        "under ExternalAuthority the controller's commanded destination (SOCTarget 0.3) \
         must govern on the BMS-pacing path too -- the latched ready-by deadline's 0.9 \
         must not raise it: soc {}",
        ev.soc
    );
}

/// With `DeadlineGuarantee`, when the deadline is NOT urgent (plenty of
/// time), the external setpoint is honoured unchanged. The BMS reports
/// no urgency (returns 0.0), so max(0.0, setpoint) = setpoint.
#[test]
fn deadline_guarantee_respects_setpoint_when_not_urgent() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.75.into());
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
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 1000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    // 19:00 with departure at 7:00 -- 12 hours remaining, SOC deficit
    // is only 0.05, needs < 1 h. BMS reports no urgency.
    env.current_time = dt(2026, 1, 1, 19, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();

    assert!(
        (power - 1000.0).abs() < 1e-6,
        "DeadlineGuarantee should respect the 1.0 kW setpoint when the deadline is not urgent, got {power}"
    );
}

/// Default `charging_priority` is `DeadlineGuarantee` -- matches real‑world
/// smart EVSE behaviour where cost optimization yields to departure readiness.
#[test]
fn charging_priority_defaults_to_deadline_guarantee() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(ev.charging_priority, ChargingPriority::DeadlineGuarantee);
}

/// `PowerLimit` is still applied as a final cap after the deadline guarantee
/// max operation. An urgent deadline raises power above the setpoint, but
/// a `PowerLimit` below the BMS‑required power caps the result.
#[test]
fn power_limit_caps_after_deadline_guarantee_max() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 2.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 1000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 3000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 0, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();

    assert!(
        power > 1000.0,
        "deadline guarantee should raise power above the 1.0 kW setpoint, got {power}"
    );
    assert!(
        power <= 3000.0 + 1e-6,
        "PowerLimit=3.0 should cap the result, got {power}"
    );
}

/// Regression: with `DeadlineGuarantee`, an EV with a low external setpoint
/// close to its departure deadline still charges at full rate when the BMS
/// determines urgency. The SOC gain significantly exceeds what the setpoint
/// alone would deliver, proving the deadline override is active.
///
/// Setup: 60 kWh, 7.2 kW L2, 0.9 η, SOC=0.3, target_soc=0.5,
/// departure at 5:00. At 1.0 kW setpoint alone, 5 h would add only
/// 0.9×5/60 = 0.075 SOC → 0.375. With deadline guarantee, the BMS
/// becomes urgent partway through and charges at full rate, pushing
/// SOC well above 0.375.
#[test]
fn deadline_guarantee_meets_target_soc_despite_low_setpoint() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 5.0,
        target_soc: 0.5,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 1000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 0, 0, 0);
    for _ in 0..20 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
        env.current_time += ChronoDuration::minutes(15);
    }

    // With setpoint alone (1.0 kW × 0.9 η × 5 h / 60 kWh = 0.075 SOC):
    // SOC would be ~0.375. Deadline guarantee raises power above the
    // setpoint when the BMS determines urgency, so SOC must be
    // significantly higher.
    assert!(
        ev.soc > 0.45,
        "DeadlineGuarantee should charge above setpoint-only rate, got SOC={} (setpoint-only would be ~0.375)",
        ev.soc
    );
}

/// Under `ExternalAuthority` with an active PowerSetpoint, the BMS
/// CC‑CV taper is not applied to the delivered power (the external
/// setpoint is used verbatim). Verify `cc_cv_derating` reports 1.0
/// even at high SOC, preventing a misleading telemetry signal that
/// would incorrectly attribute a power reduction to CC‑CV tapering.
///
/// Setup: ExternalAuthority, SOC=0.95 (> 0.85 transition), setpoint
/// active, Ready‑By deadline set. No LUT present.
#[test]
fn external_authority_reports_no_cc_cv_derating_when_setpoint_active() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.95.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(
        KEY_CHARGING_PRIORITY.to_string(),
        "ExternalAuthority".into(),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(ev.charging_priority, ChargingPriority::ExternalAuthority);

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 5.0,
        target_soc: 1.0,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 1500.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    env.current_time = dt(2026, 1, 1, 3, 0, 0);
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert!(
        ev.cc_cv_derating == 1.0,
        "ExternalAuthority + setpoint: CC‑CV derating must be 1.0 (no taper applied to external setpoint), got {}",
        ev.cc_cv_derating
    );
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (power - 1500.0).abs() < 1e-6,
        "ExternalAuthority should deliver the raw setpoint power (1500 W), got {power}"
    );
}
