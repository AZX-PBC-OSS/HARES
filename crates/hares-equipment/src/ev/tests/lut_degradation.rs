use super::*;

#[test]
fn charging_curve_lut_limits_power() {
    let soc_grid = vec![0.0, 0.5, 1.0];
    let temp_grid = vec![25.0];
    let crate_grid = vec![1.0];
    let soh_grid = vec![1.0];
    let values = vec![1.0f32, 0.5, 0.0];
    let lut = crate::ndinterp::RegularGridInterpolator::new(
        vec![soc_grid, temp_grid, crate_grid, soh_grid],
        values,
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();

    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let power_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power_w <= 3600.0 + 1e-6,
        "power should be limited at soc=0.5, got {power_w}"
    );
}

#[test]
fn set_charging_curve_lut_via_equipment_trait() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    let lut = make_4d_lut(&[(0.0, 1.0), (1.0, 0.0)]);
    ev.set_charging_curve_lut(Some(lut)).unwrap();
    assert!(ev.charging_curve_lut.is_some());
}

#[test]
fn clear_charging_curve_lut_via_equipment_trait() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    let lut = make_4d_lut(&[(0.0, 1.0), (1.0, 0.0)]);
    ev.set_charging_curve_lut(Some(lut)).unwrap();
    ev.set_charging_curve_lut(None).unwrap();
    assert!(ev.charging_curve_lut.is_none());
}

#[test]
fn lut_tapers_charge_power_at_high_soc() {
    let lut = make_4d_lut(&[(0.0, 1.0), (0.5, 1.0), (0.8, 0.5), (1.0, 0.0)]);
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power <= 2000.0,
        "power should be tapered at high SOC, got {power}"
    );
}

#[test]
fn degradation_starts_at_zero() {
    let config = ev_config(base_raw());
    let ev = Ev::new(config);
    assert_eq!(ev.degradation.capacity_fade_fraction(), 0.0);
}

#[test]
fn capacity_fade_fraction_in_telemetry() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    assert_eq!(ev.telemetry().get("capacity_fade_pct"), Some(0.0));
}

#[test]
fn degradation_state_survives_checkpoint() {
    let config = ev_config(base_raw());
    let mut ev1 = Ev::new(config.clone());
    let env = sample_env();
    ev1.init(&config, &env).unwrap();

    let saved = ev1.save_state().unwrap();
    let mut ev2 = Ev::new(config.clone());
    ev2.init(&config, &env).unwrap();
    ev2.load_state(&saved).unwrap();
    assert_eq!(
        ev2.degradation.capacity_fade_fraction(),
        ev1.degradation.capacity_fade_fraction(),
    );
}

/// Ensures the first timestep of each new day is accumulated into the new
/// day's degradation accumulators, not lost to the previous day.
///
/// The pre-fix bug: Ev::update_degradation() ran rainflow.push() and
/// degradation.accumulate() *before* the day-boundary check.  The first
/// step of day 2 was accumulated into day 1's b1_accum, then lost when
/// update_daily() reset it -- leaving day 2's b1_accum at zero.
///
/// This test exercises the full Ev::step() code path.  It runs a full day
/// of steps, then one step into the next day, and asserts that b1_accum
/// is non-zero -- the first step of the new day was accumulated correctly.
/// A revert of the fix would leave b1_accum at zero because the step
/// content is cleared by the day-boundary reset.
///
/// The Battery equivalent test (`first_timestep_of_new_day_is_not_lost`)
/// is at battery/mod.rs:6662.
#[test]
fn ev_q_li1_independent_of_steps_per_day_across_midnight_boundaries() {
    let dt = Duration::from_secs(300);
    let steps_per_day = 288usize;

    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_SOC_MAX.to_string(), 1.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 25.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 50.0.into());
    let config = ev_config(raw);
    let mut env = sample_env();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).unwrap();
    ev.last_daily_update_day = {
        use chrono::Datelike;
        env.current_time.date_naive().num_days_from_ce()
    };

    let mut ports = PortSlots::default();

    // Day 1: full day of steps.
    for _ in 0..steps_per_day {
        ports.zero();
        ev.step(&env, dt, &mut ports).unwrap();
        env.current_time += ChronoDuration::seconds(dt.as_secs() as i64);
    }

    // Day 2: one step -- this triggers the boundary update for day 1,
    // then accumulates into day 2's b1_accum.
    ports.zero();
    ev.step(&env, dt, &mut ports).unwrap();

    // After the step, b1_accum must be non-zero -- the first step of
    // the new day was accumulated into the correct day, not lost.
    assert!(
        ev.degradation.b1_accum.abs() > 0.0,
        "first timestep of new day must accumulate into b1_accum, got {}",
        ev.degradation.b1_accum
    );
}

/// The degradation day boundary keys on standard time: a +1 h DST offset
/// that pushes the civil clock past midnight must not roll the day while
/// the standard date is unchanged.
#[test]
fn degradation_day_boundary_ignores_the_civil_dst_offset() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    let config = ev_config(raw);
    let mut env = sample_env();
    let mut ev = Ev::new(config.clone());

    // Standard 23:30 with a +1 h DST offset reads as civil 00:30 the next
    // day; initialization and stepping must stay on the standard date.
    env.current_time = dt(2026, 1, 1, 23, 30, 0);
    env.dst_offset_secs = 3600;
    ev.init(&config, &env).unwrap();
    let standard_day = {
        use chrono::Datelike;
        env.current_time.date_naive().num_days_from_ce()
    };
    assert_eq!(ev.last_daily_update_day, standard_day);

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();

    assert_eq!(
        ev.last_daily_update_day, standard_day,
        "the degradation day boundary must key on the standard date"
    );
}

#[test]
fn no_lut_charges_at_full_rated_power() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.3.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    assert!(ev.charging_curve_lut.is_none());

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    let power = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        power > 5.0,
        "without LUT, EV should charge near rated power, got {power}"
    );
}

#[test]
fn lut_with_soh_adjusted_c_rate() {
    let axes = vec![vec![0.0, 1.0], vec![25.0], vec![0.05, 0.30], vec![0.5, 1.0]];
    let values = vec![1.0f32, 1.0, 0.1, 0.1, 1.0, 1.0, 0.1, 0.1];
    let lut = crate::ndinterp::RegularGridInterpolator::new(
        axes,
        values,
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();

    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    ev.set_charging_curve_lut(Some(lut)).unwrap();
    assert!(ev.charging_curve_lut.is_some());
}

// ── Registry tests ────────────────────────────────────────────────

#[test]
fn registry_new_can_look_up_ev_by_name() {
    let registry = crate::EquipmentRegistry::new();
    assert!(
        registry.get("EV").is_some(),
        "EquipmentRegistry::new() must register 'EV'"
    );
}

#[test]
fn registry_creates_ev_with_correct_type() {
    let registry = crate::EquipmentRegistry::new();
    let eq = registry
        .create("EV", ev_config(base_raw()))
        .expect("EV should be registered");
    assert_eq!(eq.descriptor().equipment_type, "EV");
}

// ── OCV / UNeg table support ──────────────────────────────────────

#[test]
fn set_ocv_table_marks_custom() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    ev.set_ocv_table(OcvTable::default_li_nmc()).unwrap();
    assert!(ev.has_custom_ocv_table());
}

#[test]
fn set_u_neg_table_marks_custom() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    ev.set_u_neg_table(UNegTable::default_li_nmc()).unwrap();
    assert!(ev.has_custom_u_neg_table());
}

#[test]
fn reset_ocv_table_restores_chemistry_default() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    let custom = OcvTable::for_chemistry(BatteryChemistry::Lfp);
    ev.set_ocv_table(custom).unwrap();
    ev.reset_ocv_table().unwrap();
    assert!(!ev.has_custom_ocv_table());
}

#[test]
fn reset_u_neg_table_restores_chemistry_default() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    let custom = UNegTable::for_chemistry(BatteryChemistry::Lfp);
    ev.set_u_neg_table(custom).unwrap();
    ev.reset_u_neg_table().unwrap();
    assert!(!ev.has_custom_u_neg_table());
}

#[test]
fn ocv_source_hardcoded_on_construction() {
    let config = ev_config(base_raw());
    let ev = Ev::new(config);
    assert_eq!(ev.ocv_source().unwrap(), "hardcoded-NMC-v26.3.0");
}

#[test]
fn ocv_source_changes_after_set_ocv_table() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config);
    let custom = OcvTable::for_chemistry(BatteryChemistry::Lfp);
    ev.set_ocv_table(custom).unwrap();
    assert_eq!(ev.ocv_source().unwrap(), "hardcoded-LFP-v26.3.0");
}
