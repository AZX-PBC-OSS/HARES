use super::*;

// ── Pack thermal / preconditioning mechanism coverage ──────────────

/// A configured charging-curve LUT's temperature axis IS the
/// temperature-dependent charge capability -- a measured curve already
/// contains the manufacturer's low-temperature derate -- so the linear BMS
/// ramp is not multiplied on top of it. The `min_charge_temp_c` safety
/// cutoff survives unconditionally: a curve cannot grant permission to
/// charge below the plating boundary.
#[test]
fn lut_temperature_axis_is_the_capability_not_the_linear_ramp() {
    // LUT: fraction 0.6 at 0 °C rising to 1.0 at 25 °C, flat in SOC.
    let lut = crate::ndinterp::RegularGridInterpolator::new(
        vec![
            vec![0.0, 1.0],  // soc
            vec![0.0, 25.0], // temperature
            vec![1.0],       // c-rate
            vec![1.0],       // soh
        ],
        vec![0.6f32, 1.0, 0.6, 1.0],
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();

    // Pack at 5 °C (linear ramp would derate to 0.5); LUT axis at 5 °C
    // interpolates to 0.6 + 0.4·(5/25) = 0.68.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 5.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let power_w = ev.telemetry().get("active_power_kw").unwrap();
    let expected = 7200.0 * 0.68;
    assert!(
        (power_w - expected).abs() < 1e-3,
        "LUT temperature axis must be the capability: expected {expected} W \
         (rated x LUT fraction), got {power_w} -- the linear ramp is being \
         multiplied on top (one physical effect applied twice)"
    );

    // Safety floor: below the plating cutoff the LUT cannot grant
    // permission to charge.
    let mut raw_cold = base_raw();
    raw_cold.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw_cold.insert(KEY_BATTERY_TEMP_C.to_string(), (-1.0f64).into());
    raw_cold.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw_cold.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw_cold.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    raw_cold.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config_cold = ev_config(raw_cold);
    let mut ev_cold = Ev::new(config_cold.clone());
    ev_cold.init(&config_cold, &sample_env()).unwrap();
    let lut2 = crate::ndinterp::RegularGridInterpolator::new(
        vec![vec![0.0, 1.0], vec![0.0, 25.0], vec![1.0], vec![1.0]],
        vec![0.6f32, 1.0, 0.6, 1.0],
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();
    ev_cold.set_charging_curve_lut(Some(lut2)).unwrap();
    let mut ports = PortSlots::default();
    ev_cold
        .step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(
        ev_cold.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "the min_charge_temp_c cutoff must zero charge power below the \
         plating boundary even when a LUT is present"
    );
}

/// Cap binding in the derate band (the normal control path for cold
/// charging with a pack-duty heater): charging draws first within the
/// supply bound, the heater takes the remainder, the port never exceeds
/// the EVSE rating, and the hand-off completes once the pack passes the
/// heater threshold.
#[test]
fn cold_charge_session_allocates_supply_bound_with_charge_priority() {
    // 8 °C pack: derate 0.8 → charge demand 5.76 kW; heater 5 kW → 5.56 kW
    // AC-equivalent; total demand 11.3 kW > the 7.2 kW rating → binding.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 8.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    // Default heater (5 kW) and threshold (5 °C): 8 °C ≤ … no -- 8 > 5, the
    // heater is off. Use a threshold above the pack temperature so the
    // heater participates: threshold 10 °C.
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 10.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let port_w = ev.telemetry().get("active_power_kw").unwrap();
    let heater_w = ev.telemetry().get("heater_power_w").unwrap();
    let heater_ac_w = heater_w / 0.9;
    let charge_leg_w = port_w - heater_ac_w;

    // The invariant: the heater never takes budget charging could use --
    // the charge leg holds its full derated demand, the heater is
    // throttled to the remainder, and the port respects the rating.
    assert!(
        (charge_leg_w - 5760.0).abs() < 1e-3,
        "charging draws first within the bound: expected the full derated \
         demand 5760 W, got {charge_leg_w}"
    );
    assert!(
        heater_w > 0.0,
        "the heater takes the remainder of the bound"
    );
    assert!(
        port_w <= 7200.0 + 1e-6,
        "port draw must never exceed the EVSE rating, got {port_w}"
    );

    // Hand-off: step until the pack passes the threshold -- the heater
    // stops and the full bound returns to charging.
    for _ in 0..40 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
        if ev.battery_temp_c > 10.0 {
            break;
        }
    }
    assert!(
        ev.battery_temp_c > 10.0,
        "the heater must warm the pack through the threshold (hand-off)"
    );
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        0.0,
        "above the threshold the heater is off -- the whole bound returns \
         to charging"
    );
}

/// The DR fraction is a multiplier on the allocated AC total, never a
/// ceiling term in the bound: with the pack-demand already below the
/// rating (the derated cold regime), `High` halves the *allocated draw*
/// and `GridEmergency` zeroes the port. The withdrawn ceiling form
/// `min(rated, limit, dr·rated)` would have no effect on a demand already
/// below half the rating.
#[test]
fn dr_scales_the_allocated_total_as_a_multiplier() {
    let make_ev = || {
        let mut raw = base_raw();
        raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
        raw.insert(KEY_BATTERY_TEMP_C.to_string(), 8.0.into());
        raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
        raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
        raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
        raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        let env = sample_env();
        ev.init(&config, &env).unwrap();
        ev
    };

    // Baseline: derated demand 5.76 kW (no heater, cap slack).
    let mut ev = make_ev();
    let env = sample_env();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let baseline = ev.telemetry().get("active_power_kw").unwrap();
    assert!((baseline - 5760.0).abs() < 1e-3);

    // High (0.5): the allocated total is halved -- 2.88 kW, not the ceiling
    // form's min(7.2, 3.6) = 3.6 (which would leave a below-half-rating
    // demand completely uncurtailed).
    let mut ev = make_ev();
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::High,
        duration_s: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!((ev.telemetry().get("active_power_kw").unwrap() - 5760.0 * 0.5).abs() < 1e-3);

    // Critical (0.25): quartered.
    let mut ev = make_ev();
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::Critical,
        duration_s: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert!((ev.telemetry().get("active_power_kw").unwrap() - 5760.0 * 0.25).abs() < 1e-3);

    // GridEmergency (0.0): a commanded zero zeroes the port.
    let mut ev = make_ev();
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert_eq!(ev.telemetry().get("active_power_kw").unwrap(), 0.0);
}

/// The taper bound lands the pack exactly on its commanded target with
/// the heater running -- the heater's diversion is covered by the charger's
/// raised import, so no overshoot and no systematic shortfall.
#[test]
fn charging_with_heater_lands_exactly_on_target() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut reached = false;
    for _ in 0..200 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
        if ev.soc >= 0.9 - 1e-9 {
            reached = true;
            break;
        }
    }
    assert!(reached, "the session must reach the 0.9 target");
    assert!(
        ev.soc <= 0.9 + 1e-9,
        "no overshoot past the commanded target with the heater running: \
         got {}",
        ev.soc
    );
}

/// A commanded `power_setpoint_w` is a total-draw bound: with the heater
/// running, its AC-equivalent is carved out within the command and the
/// charge leg receives the remainder -- the port never draws more than the
/// dispatch commands, and once the pack is warm the full command returns
/// to charging.
#[test]
fn commanded_power_setpoint_bounds_total_draw_with_heater_running() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut charge_leg_seen = 0.0_f64;
    for _ in 0..40 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
        let port_w = ev.telemetry().get("active_power_kw").unwrap();
        assert!(
            port_w <= 3000.0 + 1e-6,
            "total draw must never exceed the commanded setpoint, got {port_w}"
        );
        let heater_ac_w = ev.telemetry().get("heater_power_w").unwrap() / 0.9;
        charge_leg_seen = charge_leg_seen.max(port_w - heater_ac_w);
        if ev.battery_temp_c > 5.0 {
            break;
        }
    }
    // Once warm the heater is off and the whole command charges.
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let port_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(port_w <= 3000.0 + 1e-6);
    assert!(
        port_w > 2000.0,
        "with the pack warm the commanded setpoint returns to charging, \
         got {port_w}"
    );
    assert!(charge_leg_seen >= 0.0);
}

/// The deadline-raise exception to the setpoint bound, with the heater
/// running -- the combination the allocator's `!deadline_raise_active`
/// filter exists for, and the one surface neither sibling test touches:
/// the setpoint-bound-with-heater test has no deadline, and the
/// deadline-raise test has no heater. While a `DeadlineGuarantee` raise
/// is active the commanded setpoint is a soft floor (the total may
/// legitimately exceed it -- clamping it would defeat the deadline, the
/// exact contract conflict the resolution recorded), and the
/// supply-bound priority rule governs instead: within the EVSE rating
/// charging draws first and the heater takes the remainder -- the heater
/// never takes budget charging could use, deadline or not.
#[test]
fn urgent_deadline_with_heater_exceeds_soft_setpoint_within_the_supply_bound() {
    // Cold derate band: 2 °C → derate 0.2 → charge demand 7.2 × 0.2 =
    // 1.44 kW AC; heater 1.5 kW → 1.667 kW AC-equivalent (its carve-out
    // alone exceeds the 1.0 kW setpoint, so the charge leg under the
    // setpoint would be zero -- the deadline raise is what restores it).
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.9.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 1500.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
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

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let port_w = ev.telemetry().get("active_power_kw").unwrap();
    let heater_ac_w = ev.telemetry().get("heater_power_w").unwrap() / 0.9;

    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        1500.0,
        "preconditioning continues during a deadline raise -- the heater \
         must not be starved by the raise either"
    );
    assert!(
        port_w > 1000.0 + 1e-6,
        "the deadline raise legitimately exceeds the soft 1.0 kW setpoint \
         (clamping it would defeat the DeadlineGuarantee), got {port_w} W"
    );
    assert!(
        port_w <= 7200.0 + 1e-6,
        "the raise is bounded by the supply-bound rule (the EVSE rating), \
         not free -- got {port_w} kW"
    );
    // The priority invariant survives the raise: charging draws first --
    // the charge leg is the full derated demand, the heater takes the
    // remainder on top (a heater monopolizing the budget during a
    // deadline fails here).
    let charge_leg_w = port_w - heater_ac_w;
    assert!(
        (charge_leg_w - 7200.0 * 0.2).abs() < 1e-3,
        "charging must draw first at the derated demand (1.44 kW AC), got \
         charge leg {charge_leg_w} W"
    );
    assert!(
        (port_w - (7200.0 * 0.2 + 1500.0 / 0.9)).abs() < 1e-3,
        "the port is the composed total charge + heater AC-equivalent \
         (≈3106.7 W), got {port_w} W"
    );
}

/// A cold V2L step conserves energy across the vehicle boundary: the
/// pack's debit equals the export converted at `charging_efficiency` plus
/// the heater's unconverted DC draw, the port carries the export alone,
/// and at the reserve floor both the export and the heater stop.
#[test]
fn cold_v2l_export_conserves_pack_energy_and_stops_at_floor() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let soc_before = ev.soc;
    let capacity = ev.battery_capacity_j;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let port_w = ev.telemetry().get("active_power_kw").unwrap();
    let heater_w = ev.telemetry().get("heater_power_w").unwrap();
    assert!(
        (port_w + 3000.0).abs() < 1e-3,
        "the port carries the export alone, got {port_w}"
    );
    assert!(
        heater_w > 0.0,
        "a cold pack discharging still preconditions"
    );
    // Conservation: debit = export/eta + heater (pack-side DC), over the
    // 15-minute step.
    let debit_w = 3000.0 / 0.9 + heater_w;
    let expected_delta = debit_w * 900.0 / capacity;
    assert!(
        (soc_before - ev.soc - expected_delta).abs() < 1e-9,
        "pack debit must equal export/eta + heater draw: expected SOC delta \
         {expected_delta}, got {}",
        soc_before - ev.soc
    );

    // Floor invariant: run to the reserve -- the pack never lands below it,
    // and at the floor both the export and the heater stop.
    let mut hit_floor = false;
    for _ in 0..400 {
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
        assert!(
            ev.soc >= 0.2 - 1e-9,
            "the pack must never land below the effective floor, got {}",
            ev.soc
        );
        if ev.soc <= 0.2 + 1e-9 {
            hit_floor = true;
            break;
        }
    }
    assert!(
        hit_floor,
        "the discharge must reach the floor within the run"
    );
    // The landing step legitimately tapers the export to land exactly ON
    // the floor; the step after it is the assertion that both stop.
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert_eq!(
        ev.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "at the floor the export stops"
    );
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        0.0,
        "at the floor the heater stops with the export -- preconditioning \
         must not drain the pack below the departure floor"
    );
    assert!(ev.soc >= 0.2 - 1e-9);
}

/// The discharge arm is the one state where the heater's current crosses
/// the cell terminals -- the pack is the source for both the export
/// conversion and the heater's DC draw -- so the shared ohmic solve's
/// basis there is the pack-side total (export/η + heater). The charging
/// arm excludes the heater (pinned in
/// `heater_current_never_enters_cell_ohmic_loss_while_charging` and the
/// heater-only gate above); this pins the deliberate asymmetry from the
/// other side, so a future "symmetry cleanup" that excludes the heater on
/// both arms loses the heater's I²R exactly where the pack genuinely
/// carries the current. The oracle is the same shared solve production
/// uses, evaluated on the pack-side total draw at the post-debit SOC's
/// OCV.
#[test]
fn cold_discharge_ohmic_loss_covers_export_and_heater_terminal_currents() {
    // Premise mirrors `cold_v2l_export_conserves_pack_energy_and_stops_at_floor`:
    // a 2 °C pack (threshold 5 °C) exporting 3 kW with the heater running,
    // UA 0 so the thermal channel carries no confound.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let heater_w = ev.telemetry().get("heater_power_w").unwrap();
    assert!(
        heater_w > 0.0,
        "premise guard: a cold pack discharging still preconditions"
    );
    // The port carries the export alone -- the export magnitude observable.
    let export_w = -ev.telemetry().get("active_power_kw").unwrap();

    // Oracle: the shared solve on the pack-side total draw (export
    // converted at η plus the heater's DC draw -- both terminal currents in
    // this state) at the post-debit SOC's OCV, exactly what production
    // feeds it on the discharge arm.
    let eta = ev.charging_efficiency.max(0.01);
    let pack_dc_w = export_w / eta + heater_w;
    let ocv = ev.ocv_table.voltage_at_soc(ev.soc);
    let expected_with_heater = ev.pack_electrical().solve(ocv, -pack_dc_w).ohmic_loss_w;
    let published = ev.telemetry().get("ohmic_loss_w").unwrap();
    assert!(
        (published - expected_with_heater).abs() < 1e-6,
        "the discharge arm's ohmic loss must be I2R of the pack-side total draw \
         (export/η + heater): expected {expected_with_heater} W, got {published} W"
    );

    // Non-vacuous discrimination: excluding the heater's current (the
    // regression this gate exists to catch) drops the ohmic loss by the
    // heater's full I²R -- the 5 kW heater's ~14 A is a large share of the
    // terminal current at a 3 kW export.
    let export_dc_w = export_w / eta;
    let expected_export_only = ev.pack_electrical().solve(ocv, -export_dc_w).ohmic_loss_w;
    assert!(
        expected_with_heater > expected_export_only + 1.0,
        "the heater's terminal current must contribute measurably on the \
         discharge arm: {expected_with_heater} W with it vs {expected_export_only} W \
         without -- a discrimination gap too small to catch the regression"
    );
}

/// A preconditioning pack (charge leg zero, heater drawing, charger import
/// raised to the heater's AC-equivalent) reports `Heating`, not
/// `Charging`, and the mode/flow guard accepts the state.
#[test]
fn preconditioning_pack_reports_heating_mode() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), (-5.0f64).into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = -5.0;
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Heating)
    );
    // The production guard (the same validation the dwelling runs on every
    // CoreOutput) accepts the state: an active mode with nonzero electric
    // flow, no thermal sign to check (the EV emits no thermal_output_w).
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect("the preconditioning state must satisfy the core contract");
}

/// An EV commanded to vars at zero real power (plugged in, at target,
/// heater off) is genuinely active -- the inverter is exchanging reactive
/// power -- and reports `On`, with the guard's active-mode flow rule
/// satisfied through the reactive term.
#[test]
fn commanded_vars_at_zero_real_power_report_on_mode() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.9.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    // At target (default ready_soc = soc_max = 1.0 > 0.9 -- pin soc_max so
    // 0.9 is the target and no charge demand exists).
    ev.apply_control_unchecked(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::ReactiveSetpoint { var: 2000.0 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::On)
    );
    assert_eq!(ev.telemetry().get("active_power_kw").unwrap(), 0.0);
    assert_eq!(ev.telemetry().get("reactive_power_kvar").unwrap(), 2000.0);
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "standby var support must satisfy the core contract (Rule 1 \
                 counts reactive flow)",
    );
}

/// The away arm's CoreOutput is the dwelling-side truth: zero electric
/// flows (an off-site load must not enter the dwelling's electrical
/// summary, which feeds BMS dispatch) with a mode consistent with them --
/// `Off` -- whether the vehicle is charging away or preconditioning. The
/// mode/flow guard validates every CoreOutput; an away `Charging`/`Heating`
/// mode with zero flows fails the simulation (caught by the Python
/// integration suite during the fix; pinned here at the equipment level).
/// Away activity stays observable through `AWAY_CHARGE_POWER_KW` and
/// `HEATER_POWER_W`.
#[test]
fn away_activity_reports_off_mode_consistent_with_zero_dwelling_flows() {
    // Cold pack: preconditioning while away-charging -- the heater runs.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), (-5.0f64).into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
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
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Off)
    );
    assert!(
        ev.telemetry().get("heater_power_w").unwrap() > 0.0,
        "the away heater runs (supply = the commanded away charger)"
    );
    assert_eq!(
        ev.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "no residential port contribution while away"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "away activity with zero dwelling flows must satisfy the \
                 core contract",
    );

    // Warm pack: away charging -- same dwelling-side contract.
    let mut raw_warm = base_raw();
    raw_warm.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    raw_warm.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    let config_warm = ev_config(raw_warm);
    let mut ev_warm = Ev::new(config_warm.clone());
    ev_warm.init(&config_warm, &sample_env()).unwrap();
    ev_warm
        .apply_control_unchecked(&ControlSignal::EvPlugIn {
            state: EvConnectionState::Disconnected,
        })
        .unwrap();
    ev_warm
        .apply_control_unchecked(&ControlSignal::EvPlugIn {
            state: EvConnectionState::AwayPluggedIn,
        })
        .unwrap();
    ev_warm
        .apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: 11500.0 })
        .unwrap();
    let mut ports = PortSlots::default();
    ev_warm
        .step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(
        ev_warm.core_output().state.operating_mode,
        Some(OperatingMode::Off)
    );
    assert!(ev_warm.telemetry().get("away_charge_power_kw").unwrap() > 0.0);
    hares_types::equipment::validate_core_contract(
        ev_warm.descriptor(),
        ev_warm.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "away charging with zero dwelling flows must satisfy the core \
             contract",
    );
}

/// Preconditioning needs a supply: the heater gate keys on pack
/// temperature *whenever the vehicle is connected with an energized
/// supply* -- so with the contact open (`Disconnected`) or plugged in away
/// with no charger commanded, a cold pack must not draw or warm anything.
/// The D3 fix removed the gate's charge-demand keying; these are the
/// no-supply arms of the same gate, where the correct behavior is still
/// "off" -- the inverse regression (a heater that runs from nothing)
/// would bill phantom energy at the port or silently drain the pack to
/// warm itself.
#[test]
fn heater_does_not_run_without_a_supply_disconnected_or_away_idle() {
    // UA pinned to 0 so "warmed nothing" is exact: with no drift term the
    // pack temperature can only move if heat was actually applied.
    let make_cold_ev = || {
        let mut raw = base_raw();
        raw.insert(KEY_BATTERY_TEMP_C.to_string(), (-5.0f64).into());
        raw.insert(KEY_HEATER_POWER_W.to_string(), 1500.0.into());
        raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
        raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &sample_env()).unwrap();
        ev
    };

    // Disconnected: contact open, drift only.
    let mut ev = make_cold_ev();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let soc_before = ev.soc;
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        0.0,
        "a disconnected pack has no supply -- the heater must stay off"
    );
    assert_eq!(ev.telemetry().get("active_power_kw").unwrap(), 0.0);
    assert_eq!(ev.soc, soc_before, "nothing may debit a disconnected pack");
    assert_eq!(
        ev.battery_temp_c, -5.0,
        "with UA = 0 the temperature can only move if heat was applied -- \
         a disconnected pack must warm nothing"
    );

    // Away and idle: plugged in off-site but no away charger commanded --
    // the only modeled away supply is the commanded away charger.
    let mut ev = make_cold_ev();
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
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        0.0,
        "an away pack with no commanded charger has no supply -- the heater \
         must stay off"
    );
    assert_eq!(ev.telemetry().get("active_power_kw").unwrap(), 0.0);
    assert_eq!(ev.soc, soc_before);
    assert_eq!(
        ev.battery_temp_c, -5.0,
        "no supply means no warming: the pack must hold its temperature"
    );
}

/// A de-energized home bus removes the EVSE supply: during a utility
/// outage a cold plugged-in pack must not draw the heater (the EVSE is
/// dead -- nothing to convert, nothing to bill), while the same pack
/// *discharging* (V2L -- the vehicle itself is the supply; the cold-
/// weather outage with the vehicle backing up the home is the flagship
/// collision the floor invariant exists for) keeps preconditioning.
/// Pins both arms of the gate's dead-bus supply resolution.
#[test]
fn grid_outage_suspends_preconditioning_except_while_the_vehicle_discharges() {
    // Idle-at-home segment: cold pack, heater configured, charge
    // commanded, dead bus, no discharge.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), (-5.0f64).into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 1500.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();
    ev.apply_control_unchecked(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut env_outage = sample_env();
    env_outage.grid.voltage_pu = 0.0;
    let mut ports = PortSlots::default();
    ev.step(&env_outage, Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(
        ports.electrical.load_power_w, 0.0,
        "a dead EVSE bills nothing"
    );
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        0.0,
        "the heater must not draw during an outage -- the EVSE supply is \
         dead, so thermal management is suspended (recovering after the \
         event is bounded and modeled)"
    );
    assert_eq!(
        ev.battery_temp_c, -5.0,
        "with UA = 0 the temperature can only move if heat was applied -- \
         an outage pack must warm nothing"
    );

    // V2L segment: same dead bus, but the vehicle is discharging -- it is
    // its own supply, so preconditioning continues.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 1500.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env_outage, Duration::minutes(15), &mut ports)
        .unwrap();
    assert!(
        ev.telemetry().get("active_power_kw").unwrap() < 0.0,
        "V2L discharge is not gated by the dead bus (the EV is the source)"
    );
    assert!(
        ev.telemetry().get("heater_power_w").unwrap() > 0.0,
        "a discharging vehicle is its own supply -- a cold pack keeps \
         preconditioning through the outage (the flagship cold-weather \
         outage case), and the floor invariant bounds the draw"
    );
}

/// The heater gate is independent of charge demand: a pack already at
/// its target (zero charge demand -- nothing to charge, nothing blocked
/// by the derate) still preconditions while cold. The pre-fix gate keyed
/// heater activity on charge demand (`would_charge_underated`), which is
/// dead exactly when the vehicle is satisfied-and-cold: this is that
/// face of the D3 defect, distinct from the derate-blocked face the
/// reproduction pins.
#[test]
fn heater_preconditions_an_idle_pack_with_no_charge_demand() {
    // SOC at the target (soc_max default 1.0): charge demand is zero.
    // Pack at 3 °C: above the plating cutoff, below the 5 °C heater
    // threshold. UA = 0 isolates the heater as the only thermal term.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 1.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 3.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 1500.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();
    let soc_before = ev.soc;

    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();

    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        1500.0,
        "a cold pack preconditions even with zero charge demand -- the \
         heater gate keys on pack temperature, not on charge demand"
    );
    let port_w = ev.telemetry().get("active_power_kw").unwrap();
    let heater_ac_eq_w = 1500.0 / 0.9;
    assert!(
        (port_w - heater_ac_eq_w).abs() < 1e-6,
        "the idle heater-only state bills the heater's AC-equivalent \
         ({heater_ac_eq_w} W) at the port, got {port_w} W"
    );
    assert_eq!(
        ev.soc, soc_before,
        "the charger's raised import covers the heater exactly -- the pack \
         nets zero and SOC must not move"
    );
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Heating),
        "the idle heater-only state (charge leg zero, heater drawing) \
         reports Heating, not Charging/Off"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect("idle preconditioning must satisfy the core contract");
}

/// The DR fraction is a multiplier on the *allocated AC total* -- the
/// charge leg plus the heater's AC-equivalent -- and a commanded zero
/// (GridEmergency) suspends thermal management entirely: port and heater
/// both go to zero. The heater-composed total is the allocation the cold
/// charging session's normal control path actually runs; the withdrawn
/// ceiling form (`min(rating, limit, dr·rated)`) would have left a
/// below-half-rating demand completely uncurtailed in exactly this
/// regime, and the composition is pinned here against reintroduction.
#[test]
fn dr_scales_the_charge_plus_heater_total_and_grid_emergency_suspends_preconditioning() {
    // Pack at 4 °C → derate 0.4 → charge leg 7.2 × 0.4 = 2.88 kW AC;
    // heater 1.5 kW → 1.667 kW AC-equivalent; total 4.547 kW, cap slack.
    let make_ev = || {
        let mut raw = base_raw();
        raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
        raw.insert(KEY_BATTERY_TEMP_C.to_string(), 4.0.into());
        raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
        raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
        raw.insert(KEY_HEATER_POWER_W.to_string(), 1500.0.into());
        raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
        raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &sample_env()).unwrap();
        ev
    };
    let expected_total = 7200.0 * 0.4 + 1500.0 / 0.9;

    // Baseline: the composed total, undistorted.
    let mut ev = make_ev();
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    let baseline = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (baseline - expected_total).abs() < 1e-6,
        "baseline must be the charge+heater composed total {expected_total} \
         kW, got {baseline} kW"
    );

    // High (0.5): the *allocated total* is halved -- both legs scale.
    let mut ev = make_ev();
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::High,
        duration_s: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    let high = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (high - expected_total * 0.5).abs() < 1e-6,
        "High DR must halve the charge+heater total to \
         {} kW, got {high} kW",
        expected_total * 0.5
    );
    assert!(
        ev.telemetry().get("heater_power_w").unwrap() > 0.0,
        "routine DR throttles the heater, it does not starve it -- the \
         steady-state hold is comfortably inside High's allocation"
    );

    // GridEmergency (a commanded zero): the port zeroes AND the heater
    // suspends -- thermal management is suspended entirely until the
    // event clears, which is commanded behavior, not a defect.
    let mut ev = make_ev();
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(
        ev.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "a commanded zero zeroes the port"
    );
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        0.0,
        "a commanded zero suspends preconditioning with it -- the DR \
         multiplier applies to the allocated total, heater included"
    );
}

/// A commanded zero (`GridEmergency`) during a commanded V2L/V2G discharge
/// zeroes the exported AC power -- the port -- while the discharge dispatch
/// and the pack-side heater stay active by design (the heater's
/// discharge-side draw is bounded by the floor invariant, not the DR
/// fraction). The pack then nets negative on the heater's DC draw alone,
/// and `classify_mode` -- keying on the pack-side net rate -- reports
/// `Discharging` with every published flow at zero: the exported AC power
/// is `-0.0`, no reactive is served (unity power factor on a zero inverter
/// leg), and the EV emits no thermal or fuel. The mode-flow guard's Rule 1
/// (an active mode requires a nonzero flow) rejects that (mode, flows)
/// pair, and the dwelling's post-step `validate_core_contract` fails the
/// simulation -- the cold-weather V2L backup event, the plan's flagship
/// discharge case, is exactly where a grid emergency and a cold pack
/// collide.
#[test]
fn grid_emergency_discharge_with_running_heater_publishes_a_guard_valid_output() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
    ev.init(&config, &env).unwrap();
    // The V2L dispatch: a negative setpoint with V2L enabled.
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    // The commanded zero: the DR fraction zeroes the export while the
    // heater's pack-side draw is deliberately left DR-unbounded.
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    // The corner's observable shape: the heater draws from the pack while
    // the port exports nothing.
    assert_eq!(
        ev.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "the commanded zero must zero the port export"
    );
    assert!(
        ev.telemetry().get("heater_power_w").unwrap() > 0.0,
        "the discharge-side heater is bounded by the floor invariant, not \
         the DR fraction -- it keeps preconditioning through the event"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "a GridEmergency V2L step with the pack heater running must publish \
             a (mode, flows) pair the core contract accepts",
    );
}

/// The same GridEmergency discharge corner through the V2G leg: both
/// discharge legs share `compute_discharge` and the pack-side heater
/// netting, so the class spans them -- a fix keyed to the V2L leg alone
/// would leave the grid-service leg failing the same guard.
#[test]
fn grid_emergency_v2g_discharge_with_running_heater_publishes_a_guard_valid_output() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2G_SOC_RESERVE.to_string(), 0.3.into());
    raw.insert(KEY_V2G_MAX_DISCHARGE_W.to_string(), 5000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -5000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(
        ev.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "the commanded zero must zero the port export on the V2G leg too"
    );
    assert!(
        ev.telemetry().get("heater_power_w").unwrap() > 0.0,
        "the V2G leg's pack-side heater is bounded by the floor invariant, \
         not the DR fraction"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "a GridEmergency V2G step with the pack heater running must publish \
             a (mode, flows) pair the core contract accepts",
    );
}

/// The GridEmergency discharge corner's *label* is the fix's semantic
/// content, and the contract-validity gates above cannot pin it: `Off`
/// with zero flows passes `validate_core_contract` exactly as `Standby`
/// does, so a regression that relabels the pack-fed preconditioning pack
/// (the export commanded to zero while the discharge-side heater draws
/// from the pack) as `Off` would stay green above while losing the label
/// the fix defines -- energized and connected, exchanging nothing at the
/// port, the same label the stationary Battery reports for a
/// commanded-zero discharge and the guard's own `resolve_idle` maps
/// active-with-zero-flow states to. This gate pins the mode **value** on
/// the shared `classify_mode` choke point (one call site, both discharge
/// legs through `compute_discharge` -- the V2G leg's gate above proves
/// the corner is reached on that leg too), and -- in the restore family's
/// round-trip pattern -- the checkpointed label at restore: a restore
/// that re-derived the mode from the zero port (`Off`) would silently
/// lose the saved state's discharge dispatch, guard-valid, uncaught by
/// the mid-discharge restore gate (whose premise exports nonzero).
#[test]
fn pack_fed_preconditioning_reports_and_restores_standby_mode() {
    // Premise mirrors `grid_emergency_discharge_with_running_heater…`
    // (the V2L leg): a cold pack discharging with the heater running,
    // the export commanded to zero by a GridEmergency DR event.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 2.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    env.weather.outdoor_temp_c = 2.0;
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    // Non-vacuous preconditions: the corner is really the corner (zero
    // port, running heater -- the same shape the gates above assert).
    assert_eq!(
        ev.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "precondition: the commanded zero zeroes the port export"
    );
    assert!(
        ev.telemetry().get("heater_power_w").unwrap() > 0.0,
        "precondition: the discharge-side heater keeps preconditioning \
         through the event"
    );
    // The gate's own content: the step's label is `Standby` -- not `Off`,
    // which the contract would accept just as silently.
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Standby),
        "a pack-fed preconditioning pack must report `Standby` -- energized \
         and connected, exchanging nothing at the port -- not `Off`"
    );

    // The restore face: the checkpointed label survives the round-trip
    // (the restore publishes the checkpointed `last_mode` verbatim, so
    // the restored state matches the saved state -- the family's contract).
    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();
    assert_eq!(
        restored.core_output().state.operating_mode,
        Some(OperatingMode::Standby),
        "a checkpoint saved in the pack-fed preconditioning corner must \
         restore the `Standby` label -- a restore that re-derives the mode \
         from the zero port loses the saved state's discharge dispatch"
    );
    hares_types::equipment::validate_core_contract(
        restored.descriptor(),
        restored.core_output(),
        &mut Vec::new(),
    )
    .expect("the restored (mode, flows) pair must satisfy the core contract");
}

/// A charge leg below the mode classifier's `1e-9` kW charging threshold
/// must still publish a (mode, flows) pair the core contract accepts.
/// The taper limit is a continuum -- `(soc_limit − soc) · capacity / dt /
/// η` -- so any SOC residue below the target produces a nonzero charge
/// leg, and a residue small enough (float dust after a taper landing, or
/// a hand-set SOC 1e-12 below target) puts the pack-side net below the
/// classifier's charging threshold while the published electric flow is
/// still nonzero: `classify_mode` reports `Off`, and the mode-flow
/// guard's Rule 2 (Off forbids non-zero flows) rejects the pair -- the
/// dwelling's post-step `validate_core_contract` fails the simulation.
/// Pre-fix the classifier keyed on the port power's sign (any positive
/// power charged -- active mode with a nonzero flow, guard-safe); the
/// threshold introduced the window.
#[test]
fn sub_threshold_charge_leg_off_mode_still_publishes_a_nonzero_flow() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.899_999_999_999_f64.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    // Target 0.9 with the SOC 1e-12 below it: the taper limit is
    // ~2.7e-10 kW, inside the classifier's sub-threshold window (0, 1e-9]
    // kW -- nonzero at the port, below the charging classification.
    ev.apply_control_unchecked(&ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    // The corner's observable shape: the charge leg really flowed -- a
    // nonzero, sub-threshold port draw.
    let port_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        port_w > 0.0 && port_w <= 1e-6,
        "precondition: the charge leg must be nonzero and within the \
         classifier's sub-threshold window (0, 1e-6] W, got {port_w}"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "a sub-threshold charge leg must publish a (mode, flows) pair the \
             core contract accepts -- Off with a nonzero flow fails Rule 2",
    );
}

/// The natural-reachability face of the sub-threshold window: a real
/// charging session's last step before the target is taper-limited
/// (headroom below one step's demand-limited SOC gain), and the residue
/// the landing leaves is float-dust -- one to a few ULPs of the target
/// SOC. The violation window is `residue ≲ 4.2e-12 SOC` (the charge
/// leg's post-η net ≤ the classifier's 1e-9 kW threshold while the
/// pre-η port flow stays nonzero), so a landing that rounds short by
/// even one ULP of 0.9 (≈1.1e-16) lands inside it. This sweep drives
/// landings from legal starting SOCs across the whole residue range --
/// a single ULP below the target up to demand-limited overshoots --
/// collecting (not failing fast on) any step whose published (mode,
/// flows) pair the dwelling's contract rejects, then asserts none. The
/// failure message is the measured boundary map; the 1e-12 residue is
/// intentionally absent (the dedicated gate above owns it). A clean
/// sweep would be the evidence that the corner needs an adversarial
/// SOC rather than an ordinary charging session.
#[test]
fn taper_landings_across_a_soc_sweep_publish_contract_valid_outputs() {
    let one_ulp_below_target = f64::from_bits(0.9_f64.to_bits() - 1);
    let residues = [
        0.9 - one_ulp_below_target,
        1e-15,
        1e-13,
        4e-12,
        1e-11,
        1e-10,
        1e-8,
        1e-6,
        1e-4,
        1e-3,
        1e-2,
        0.027,
    ];
    let mut violating: Vec<f64> = Vec::new();
    for residue in residues {
        let mut raw = base_raw();
        raw.insert(
            KEY_INITIAL_SOC.to_string(),
            (0.9 - residue).clamp(0.0, 1.0).into(),
        );
        raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
        raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        let env = sample_env();
        ev.init(&config, &env).unwrap();
        ev.apply_control_unchecked(&ControlSignal::SOCTarget {
            target_soc: 0.9,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        for _ in 0..24 {
            let mut ports = PortSlots::default();
            ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
            if hares_types::equipment::validate_core_contract(
                ev.descriptor(),
                ev.core_output(),
                &mut Vec::new(),
            )
            .is_err()
            {
                violating.push(residue);
                break;
            }
            if ev.soc >= 0.9 {
                break;
            }
        }
        assert!(
            ev.soc >= 0.9,
            "precondition: the charge from residue {residue} must reach \
             the target within the step budget, got {}",
            ev.soc
        );
    }
    assert!(
        violating.is_empty(),
        "taper landings from these SOC residues below the charge target \
         published (mode, flows) pairs the dwelling's core contract \
         rejects (Off mode with a nonzero sub-threshold charge flow -- \
         the violation window measured against the classifier's 1e-9 kW \
         threshold): {violating:?}"
    );
}

/// The discharge-side mirror of
/// `sub_threshold_charge_leg_off_mode_still_publishes_a_nonzero_flow`:
/// the same exact-sign keying on the export leg -- a V2L landing that
/// rounds short of the reserve floor leaves the next step's export
/// capped to the float-dust headroom (inside (−1e-9, 0) kW, nonzero at
/// the port), and the pre-fix `< −1e-9` epsilon classified it `Off`
/// while the published electric flow carried the value -- the same
/// Rule 2 violation (Off forbids nonzero flows) the charge-side gate
/// pins from the other leg. One gate on the shared `classify_mode`
/// choke point: the charge-side gate cannot catch an export-leg epsilon
/// regression (its premise is a charge leg), so this is a distinct face
/// of the same mechanism, not a repeat.
#[test]
fn sub_threshold_export_leg_discharge_mode_still_publishes_a_nonzero_flow() {
    // The floor mirror of the charge gate's premise: the SOC sits 1e-12
    // ABOVE the reserve floor, so the discharge budget caps the export
    // to the float-dust headroom -- ~2.2e-10 kW at this capacity, inside
    // (−1e-9, 0) -- nonzero at the port, below the old classification
    // threshold.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.200_000_000_001_f64.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    // The corner's observable shape: the export really flowed -- a
    // nonzero, sub-threshold negative port flow.
    let port_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (-1e-6..0.0).contains(&port_w),
        "precondition: the export leg must be nonzero and within the \
         classifier's sub-threshold window (−1e-6, 0] W, got {port_w}"
    );
    // The label: the tiny export is a grid-facing discharge -- `Discharging`,
    // never `Off` (which the guard would reject with the nonzero flow).
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Discharging),
        "a sub-threshold export leg must report `Discharging` -- not `Off`, \
         which pairs with the nonzero published flow into a Rule 2 violation"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "a sub-threshold export leg must publish a (mode, flows) pair the \
             core contract accepts -- Off with a nonzero flow fails Rule 2",
    );
}

/// A latched var setpoint must not be served by a de-energized EVSE: the
/// dead-bus gate zeroes the reactive flow (`compute_reactive_var` is
/// skipped when the bus is dead and the leg is not discharging), so an
/// outage step while charging-idle publishes `Off` with all-zero flows --
/// a vars leak here would publish the vars-only `On` mode on a dead bus
/// (physically impossible: a dead EVSE cannot exchange vars), so the
/// mode and the reactive flow are pinned together with the contract.
#[test]
fn dead_bus_suppresses_a_latched_var_setpoint_flows_all_zero() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    // Warm pack (ambient-resolved at the 10 °C test environment, above the
    // 5 °C heater threshold): charging-idle, no heater, only the latched
    // var command.
    ev.apply_control_unchecked(&ControlSignal::ReactiveSetpoint { var: 1000.0 })
        .unwrap();
    let mut env_outage = sample_env();
    env_outage.grid.voltage_pu = 0.0;

    let mut ports = PortSlots::default();
    ev.step(&env_outage, Duration::minutes(15), &mut ports)
        .unwrap();

    assert_eq!(
        ev.telemetry().get("reactive_power_kvar").unwrap(),
        0.0,
        "a de-energized EVSE must serve no vars -- the dead-bus gate zeroes \
         the latched setpoint"
    );
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Off),
        "with the reactive flow zeroed by the dead bus, the mode must be \
         Off -- not the vars-only `On` label a served setpoint would earn"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect("the dead-bus step must publish a guard-valid pair");
}

/// The away arm zeroes the reactive flow: a latched var setpoint must not
/// leak into the away state, whose mode is `Off` with zero dwelling flows
/// -- a leak would pair `Off` with a nonzero reactive flow (Rule 2) and
/// kill every dwelling step while the vehicle is off-site.
#[test]
fn away_arm_zeroes_a_latched_var_setpoint_off_mode_flows_all_zero() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::ReactiveSetpoint { var: 1000.0 })
        .unwrap();
    // The away transition goes through Disconnected (the same path the
    // away-charging tests take).
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    assert_eq!(
        ev.telemetry().get("reactive_power_kvar").unwrap(),
        0.0,
        "the away arm must zero the latched var setpoint -- an off-site \
         vehicle contributes no reactive flow to the dwelling"
    );
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Off),
        "the away mode is `Off`, the dwelling-side truth -- and it must \
         pair with the zeroed flows or Rule 2 fails every dwelling step"
    );
    hares_types::equipment::validate_core_contract(
        ev.descriptor(),
        ev.core_output(),
        &mut Vec::new(),
    )
    .expect("the away step must publish a guard-valid pair");
}

/// The out-of-domain whipsaw pathology stays gone: through ten days of
/// physical-temperature charge/drive cycling the usable capacity stays
/// within a physical band of rated and day-over-day changes stay bounded.
/// Pre-fix, misattributed charger losses drove the pack to 165--281 °C and
/// the Smith 2017 fit returned negative fade -- capacity whipsawing
/// 75 → 208 → 75 kWh day over day.
#[test]
fn usable_capacity_stays_physical_through_daily_cycling() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.9.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let mut env = sample_env();
    // A step helper that advances the clock: the degradation model's
    // capacity recomputation fires at day boundaries, so a test that never
    // crosses midnight exercises a degenerate path (capacity never
    // recomputed) and proves nothing.
    let step = |ev: &mut Ev, env: &mut EnvironmentState| {
        let mut ports = PortSlots::default();
        ev.step(env, Duration::minutes(15), &mut ports).unwrap();
        env.current_time += ChronoDuration::minutes(15);
    };
    ev.init(&config, &env).unwrap();

    let rated = ev.battery_capacity_j;
    let mut prev_capacity = ev.battery_capacity_j;
    for _day in 0..10 {
        // Overnight at target (calendar aging at rest, physical temps).
        for _ in 0..64 {
            step(&mut ev, &mut env);
        }
        // Daily drive: 15 kWh delivered while disconnected (drive I²R
        // through the pack electrical model).
        ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
            state: EvConnectionState::Disconnected,
        })
        .unwrap();
        ev.apply_control_unchecked(&ControlSignal::EvDrive {
            energy_j: 15.0 * 3.6e6,
        })
        .unwrap();
        step(&mut ev, &mut env);
        // Home, charge back to target.
        ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
            state: EvConnectionState::HomePluggedIn,
        })
        .unwrap();
        for _ in 0..32 {
            step(&mut ev, &mut env);
            if ev.soc >= 0.9 - 1e-9 {
                break;
            }
        }
        let capacity = ev.battery_capacity_j;
        assert!(
            (0.5 * rated..=1.5 * rated).contains(&capacity),
            "usable capacity must stay within a physical band of rated \
             ({rated} kWh), got {capacity}"
        );
        assert!(
            // The physical day-over-day bound: the reversible temperature
            // derate spans ≈8% across the residential cold band (0.86 at
            // 0 °C to ~1.0 at 25 °C) plus the break-in loss's first-day
            // step (≤2.8%) -- anything beyond ~11% is the whipsaw class.
            (capacity - prev_capacity).abs() <= 0.11 * rated,
            "day-over-day capacity change must stay bounded (<= 11% of \
             rated: the derate span plus the break-in transient), changed \
             by {}",
            capacity - prev_capacity
        );
        prev_capacity = capacity;
    }
}

/// Acceptance: over a year of daily driving, charging and idle at
/// several pack temperatures, the EV battery's capacity never exceeds its
/// rating: the degradation fade never goes negative, the degradation-
/// adjusted rating (`rated · SOH`, the charging-LUT divisor and the seed's
/// counterpart of the Battery's `capacity_kwh_nominal`) never rises above
/// `rated`, and the live usable capacity never exceeds the reversibly
/// derated rating (`rated · derate`). A capacity above the rating is the
/// reversible thermal layer's alone, never the degradation model's.
///
/// Source: NREL SSC's capacity layer applies the lifetime fraction to
/// `qmax_lifetime` only when it decreases from `qmax_init`
/// (`capacity_lithium_ion_t::updateCapacityForLifetime`,
/// `shared/lib_battery_capacity.cpp`), so the reference battery's capacity
/// starts at nameplate and can only fall. Pre-fix, HARES's first midnight
/// degradation update surfaced the model's raw BOL level (min(QLi, Qneg) =
/// 1.009) as a negative fade and the 60 kWh pack's capacity rose to
/// 60.54 kWh.
#[test]
fn ev_capacity_never_exceeds_its_rating() {
    for temp_c in [-15.0, 0.0, 25.0, 45.0] {
        let mut raw = base_raw();
        raw.insert(KEY_INITIAL_SOC.to_string(), 0.9.into());
        raw.insert(KEY_BATTERY_TEMP_C.to_string(), temp_c.into());
        // Hold the pack at its temperature (no thermal coupling) and keep
        // charging physical at the cold end: the subject is the capacity
        // invariant, not the cold-charge derating.
        raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
        raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
        raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), (-25.0).into());
        raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), (-15.0).into());
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        let mut env = sample_env();
        ev.init(&config, &env).unwrap();

        let rated = ev.battery_capacity_j_rated;
        let step = |ev: &mut Ev, env: &mut EnvironmentState| {
            let mut ports = PortSlots::default();
            ev.step(env, Duration::from_secs(3600), &mut ports).unwrap();
            env.current_time += ChronoDuration::seconds(3600);

            let fade = ev.degradation.capacity_fade_fraction();
            assert!(
                fade >= 0.0,
                "{temp_c} °C: the degradation fade must never be negative, \
                 got {fade}"
            );
            assert!(
                rated * (1.0 - fade) <= rated + 1e-9,
                "{temp_c} °C: the degradation-adjusted rating \
                 rated·(1−fade) = {} must never exceed rated {rated}",
                rated * (1.0 - fade)
            );
            // The live capacity's excess over the rating must be the
            // reversible thermal layer's alone, at the pack's live
            // temperature: the degradation (SOH) factor contributes nothing
            // above 1.
            let live_derate = capacity_derate_at(ev.battery_temp_c);
            let soh = 1.0 - fade;
            assert!(
                ev.battery_capacity_j <= rated * soh * live_derate + 1e-6,
                "{temp_c} °C: usable capacity {} must never exceed the \
                 reversibly derated rating {} at the live pack temperature \
                 {} °C (the excess must be the thermal layer's alone)",
                ev.battery_capacity_j,
                rated * live_derate,
                ev.battery_temp_c
            );
        };

        for _day in 0..365 {
            // Overnight at home: plug in and charge toward the target (the
            // strategy idles the charge once there).
            ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
                state: EvConnectionState::HomePluggedIn,
            })
            .unwrap();
            for _ in 0..10 {
                step(&mut ev, &mut env);
            }
            // Idle the rest of the evening.
            for _ in 0..2 {
                step(&mut ev, &mut env);
            }
            // Daily drive: 15 kWh delivered while disconnected.
            ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
                state: EvConnectionState::Disconnected,
            })
            .unwrap();
            ev.apply_control_unchecked(&ControlSignal::EvDrive {
                energy_j: 15.0 * 3.6e6,
            })
            .unwrap();
            step(&mut ev, &mut env);
            // Idle daytime hours to complete the 24.
            for _ in 0..11 {
                step(&mut ev, &mut env);
            }
        }
    }
}

#[test]
fn charge_derate_applied_before_taper_limit() {
    // Heater pinned off: the subject is the derate-before-taper ordering,
    // and the heater's AC-equivalent on the port would confound the power
    // comparison.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 5.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config_cold = ev_config(raw);

    let mut raw_warm = base_raw();
    raw_warm.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw_warm.insert(KEY_BATTERY_TEMP_C.to_string(), 20.0.into());
    raw_warm.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw_warm.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw_warm.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw_warm.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config_warm = ev_config(raw_warm);

    let mut ev_cold = Ev::new(config_cold.clone());
    let mut ev_warm = Ev::new(config_warm.clone());
    let env = sample_env();
    ev_cold.init(&config_cold, &env).unwrap();
    ev_warm.init(&config_warm, &env).unwrap();

    let mut p_cold = PortSlots::default();
    let mut p_warm = PortSlots::default();
    ev_cold
        .step(&env, Duration::minutes(15), &mut p_cold)
        .unwrap();
    ev_warm
        .step(&env, Duration::minutes(15), &mut p_warm)
        .unwrap();

    let power_cold = ev_cold.telemetry().get("active_power_kw").unwrap();
    let power_warm = ev_warm.telemetry().get("active_power_kw").unwrap();
    assert!(
        power_cold < power_warm,
        "derated power ({power_cold}) must be less than full power ({power_warm}) at same SOC"
    );
    let ratio = power_cold / power_warm;
    assert!(
        (ratio - 0.5).abs() < 0.05,
        "power ratio should be ~0.5 (derate factor), got {ratio}"
    );
}

// ── Typed cold-charging field path tests ───────────────────────────

#[test]
fn typed_config_reads_cold_charging_and_strategy_fields() {
    // The raw payload path is gone: the same field set lands through the
    // typed config.
    let strategy_json = serde_json::to_string(&ChargingStrategy::Nightly {
        off_peak_start_hour: 22.0,
        off_peak_end_hour: 6.0,
        target_soc: 0.8,
    })
    .unwrap();
    let mut raw = base_raw();
    raw.insert(
        KEY_MIN_CHARGE_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(-10.0),
    );
    raw.insert(
        KEY_FULL_POWER_TEMP_C.to_string(),
        crate::config::ConfigValue::Float(15.0),
    );
    raw.insert(
        KEY_HEATER_POWER_W.to_string(),
        crate::config::ConfigValue::Float(500.0),
    );
    raw.insert(
        KEY_HEATER_THRESHOLD_C.to_string(),
        crate::config::ConfigValue::Float(5.0),
    );
    raw.insert(
        KEY_THERMAL_MASS_J_PER_K.to_string(),
        crate::config::ConfigValue::Float(30_000.0),
    );
    raw.insert(
        KEY_UA_W_PER_K.to_string(),
        crate::config::ConfigValue::Float(8.0),
    );
    raw.insert(
        KEY_CHARGING_STRATEGY.to_string(),
        crate::config::ConfigValue::Text(strategy_json),
    );

    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    assert_eq!(ev.min_charge_temp_c, -10.0);
    assert_eq!(ev.full_power_temp_c, 15.0);
    assert_eq!(ev.heater_power_w, 500.0);
    assert_eq!(ev.heater_threshold_c, 5.0);
    assert_eq!(ev.thermal_mass_j_per_k, 30_000.0);
    assert_eq!(ev.ua_w_per_k, 8.0);
    assert_eq!(
        ev.charging_strategy(),
        &ChargingStrategy::Nightly {
            off_peak_start_hour: 22.0,
            off_peak_end_hour: 6.0,
            target_soc: 0.8,
        }
    );
}

#[test]
fn raw_config_cold_charging_defaults_preserved() {
    // The placeholder constructor holds the typed defaults (the raw
    // payload path is gone; init replaces them from the config or the
    // cascade). The defaults derive from the default capacity (75 kWh).
    let ev = Ev::new(EquipmentConfig::raw(
        "test_ev".to_string(),
        "EV".to_string(),
        HashMap::new(),
    ));

    assert_eq!(ev.min_charge_temp_c, DEFAULT_MIN_CHARGE_TEMP_C);
    assert_eq!(ev.full_power_temp_c, DEFAULT_FULL_POWER_TEMP_C);
    assert_eq!(ev.heater_power_w, DEFAULT_HEATER_POWER_W);
    assert_eq!(ev.heater_threshold_c, DEFAULT_HEATER_THRESHOLD_C);
    // Thermal defaults are capacity-derived (pack mass × cell specific
    // heat; area-scaled UA), not flat constants.
    assert_eq!(
        ev.thermal_mass_j_per_k,
        default_thermal_mass_j_per_k(DEFAULT_CAPACITY_J)
    );
    assert_eq!(ev.ua_w_per_k, default_ua_w_per_k(DEFAULT_CAPACITY_J));
    assert_eq!(
        ev.charging_strategy(),
        &ChargingStrategy::Immediate { target_soc: 1.0 }
    );
}

/// A dispatched `power_limit_w = 0` is the second entry to the
/// commanded-zero invariant (GridEmergency is the first, covered in the
/// DR test): the limit enters through the *supply bound* --
/// `min(rating, power_limit)` at ev/mod.rs -- not through the DR
/// multiplier, so a regression that applies the dispatched limit only to
/// the charge leg (leaving the heater drawing under a commanded zero)
/// is invisible to the DR test and caught here. The port zeroes and the
/// heater suspends with it: the commanded zero removes the supply, and
/// spending dispatch budget on warming is not available without one.
#[test]
fn commanded_power_limit_zero_suspends_preconditioning_with_the_port() {
    // Cold derate band (4 °C → charge demand 2.88 kW AC) with the heater
    // on: without the limit this draws the composed total; the commanded
    // zero must take both legs to zero.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 4.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 1500.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_POWER_LIMIT_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();
    let temp_before = ev.battery_temp_c;

    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .unwrap();
    assert_eq!(
        ev.telemetry().get("active_power_kw").unwrap(),
        0.0,
        "a dispatched power_limit_w = 0 must zero the port"
    );
    assert_eq!(
        ev.telemetry().get("heater_power_w").unwrap(),
        0.0,
        "the commanded zero must suspend the heater with the port -- the \
         limit bounds the charger's whole AC input (charge leg + heater \
         AC-equivalent), not the charge leg alone"
    );
    assert_eq!(
        ev.battery_temp_c, temp_before,
        "with UA = 0 the temperature can only move if heat was applied -- \
         a zero-limited step must warm nothing"
    );
}

/// The capacity-derived thermal defaults carry their cited densities, and
/// the derivation *scales* with capacity -- the anti-flat-constant
/// invariant. D1's defect was a flat 20 kJ/K mass for every pack; a
/// regression to any flat constant can pass the 75 kWh parked-pack
/// regression's window while silently mis-scaling every other vehicle
/// size (a 14.8 kWh PHEV is not a 75 kWh BEV). Cited values: pack mass
/// 6.4 kg/kWh × 1000 J/(kg·K) Li-ion cell specific heat → 480 kJ/K at
/// 75 kWh; UA 5.0 W/K × (capacity/13.5)^(2/3) area scaling anchored at
/// the stationary Battery's enclosed-pack default → ≈15.7 W/K at 75 kWh;
/// n_parallel = ceil(pack Ah / 5 Ah 21700 cell) → 43 at 75 kWh on 96S.
/// The paired-capacity assertions pin the scaling law itself: mass
/// linear, UA a 2/3 power law.
#[test]
fn capacity_derived_thermal_defaults_match_cited_densities_and_scale_with_capacity() {
    let mass_75 = default_thermal_mass_j_per_k(75.0 * 3.6e6);
    assert_eq!(
        mass_75, 480_000.0,
        "75 kWh × 6.4 kg/kWh × 1000 J/(kg·K) = 480 kJ/K exactly"
    );
    let ua_75 = default_ua_w_per_k(75.0 * 3.6e6);
    assert!(
        (ua_75 - 15.7).abs() < 0.1,
        "UA at 75 kWh is 5.0 × (75/13.5)^(2/3) ≈ 15.7 W/K, got {ua_75}"
    );
    assert_eq!(
        default_n_parallel(75.0 * 3.6e6),
        43,
        "75 kWh on 96S at 3.7 V nominal is 211 Ah → ceil(211/5 Ah) = 43P"
    );

    // The scaling law, not just one point: half the capacity → half the
    // mass (linear) and UA × (1/2)^(2/3) (area scaling). A flat constant
    // fails both.
    let mass_37 = default_thermal_mass_j_per_k(37.5 * 3.6e6);
    assert_eq!(mass_37, mass_75 / 2.0);
    let ua_37 = default_ua_w_per_k(37.5 * 3.6e6);
    assert!((ua_37 - ua_75 * 0.5f64.powf(2.0 / 3.0)).abs() < 1e-9);
    assert!(mass_37 < mass_75 && ua_37 < ua_75);
}

#[test]
fn raw_and_typed_config_cold_derate_equivalence() {
    // The typed path: -15 C min, 10 C full, battery at 0 C (derate = 0.6).
    // The raw payload path is gone: a raw config is refused at init, so
    // the equivalence test's raw half is the refusal.
    let mut raw_data = HashMap::new();
    raw_data.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw_data.insert(KEY_CHARGING_LEVEL.to_string(), "L2".into());
    raw_data.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    raw_data.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let raw_config = EquipmentConfig::raw("test_ev".to_string(), "EV".to_string(), raw_data);
    let mut raw_ev = Ev::new(raw_config.clone());

    let cfg = EvConfig {
        capacity_j: 60.0 * 3.6e6,
        max_charging_power_w: 7200.0,
        min_charge_temp_c: Some(-15.0),
        full_power_temp_c: Some(10.0),
        battery_temp_c: Some(0.0),
        initial_soc: Some(0.3),
        ..minimal_ev_config()
    };
    let typed = EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg).unwrap();
    let mut typed_ev = Ev::new(typed.clone());
    let env = sample_env();
    typed_ev.init(&typed, &env).unwrap();

    assert_eq!(typed_ev.min_charge_temp_c, -15.0);
    assert_eq!(typed_ev.full_power_temp_c, 10.0);

    // The derate read post-init (the pack at 0 C, the ramp -15 to 10):
    // the ramp's linear value, and the step charges at the derated rate,
    // below the level's full power.
    let typed_derate = typed_ev.telemetry().get("charge_derate");
    assert_eq!(
        typed_derate,
        Some(0.6),
        "the 0 C pack between -15 and 10 derates to the ramp's linear value"
    );
    raw_ev
        .init(&raw_config, &env)
        .expect_err("a raw EV payload is refused at init");
    let mut ports = PortSlots::default();
    typed_ev
        .step(&env, Duration::minutes(15), &mut ports)
        .unwrap();

    let typed_power = typed_ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        typed_power > 0.0 && typed_power <= 7200.0,
        "the cold pack charges at or below the level's power, got {typed_power}"
    );
}

/// Raw and typed init paths produce the same `battery_temp_c` when the
/// config key is absent from both. This test would have failed before the
/// fix because the raw path defaulted to 20.0 and the typed path defaulted
/// to the environment's outdoor temperature.
#[test]
fn raw_and_typed_default_battery_temp_c_are_consistent() {
    let env = sample_env();

    // Raw construction (registry factory path -- cannot init, raw configs
    // are refused at init): no battery_temp_c key → the pre-init
    // placeholder DEFAULT_BATTERY_TEMP_C, which init replaces by cascade.
    let raw_config = EquipmentConfig::raw("test_ev".to_string(), "EV".to_string(), base_raw());
    let raw_ev = Ev::new(raw_config);
    assert_eq!(raw_ev.battery_temp_c, DEFAULT_BATTERY_TEMP_C);

    // Typed path (the production init path): None battery_temp_c →
    // outdoor ambient (the Battery's cascade -- explicit config, else
    // ambient; the EV has no zone). The placeholder never survives into
    // the simulation.
    let cfg = EvConfig {
        battery_temp_c: None,
        ..minimal_ev_config()
    };
    let typed = EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg).unwrap();
    let mut typed_ev = Ev::new(typed.clone());
    typed_ev.init(&typed, &env).unwrap();
    assert_eq!(typed_ev.battery_temp_c, env.weather.outdoor_temp_c);
}

/// Both paths honour an explicit `battery_temp_c` value when present in config.
#[test]
fn raw_and_typed_explicit_battery_temp_c_is_honoured() {
    let env = sample_env();

    // The raw path is gone: the placeholder constructor's explicit-key
    // read is the typed default's, and the raw config is refused at
    // init. The explicit value honours only the typed path now.
    let cfg = EvConfig {
        battery_temp_c: Some(35.0),
        ..minimal_ev_config()
    };
    let typed = EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg).unwrap();
    let mut typed_ev = Ev::new(typed.clone());
    typed_ev.init(&typed, &env).unwrap();

    assert_eq!(typed_ev.battery_temp_c, 35.0);

    // The omitted key's cascade: the outdoor ambient (the sample's 10 C).
    let omitted = EvConfig {
        ..minimal_ev_config()
    };
    let typed =
        EquipmentConfig::from_typed("test_ev2".to_string(), "EV".to_string(), omitted).unwrap();
    let mut omitted_ev = Ev::new(typed.clone());
    omitted_ev.init(&typed, &env).unwrap();
    assert_eq!(omitted_ev.battery_temp_c, 10.0);
}
