use super::*;
use crate::hvac::ThermostatMode;
use crate::hvac::heat_pump::defrost::DefrostCycleState;

/// Preserved HVAC continuity on a heat-pump heater resets its elapsed cycle,
/// defrost, startup, ER lockout, control, and DR state on a reused replacement
/// while keeping its configured short-cycle bounds and transferred thermostat
/// state.
#[test]
fn hvac_continuity_resets_heat_pump_timers_and_keeps_configured_bounds() {
    let mut cfg = heater_config();
    cfg.test_extras_mut()
        .insert("min_on_time_s".to_string(), 120.0.into());
    cfg.test_extras_mut()
        .insert("min_off_time_s".to_string(), 180.0.into());
    let environment = env(18.0, -5.0, 0.005);
    let now = environment.current_time;

    let mut donor = ASHPHeater::new(cfg.clone());
    donor.init(&cfg, &environment).unwrap();
    assert_eq!(donor.core.hvac.thermostat_fsm.min_on_time_s, 120.0);
    assert_eq!(donor.core.hvac.thermostat_fsm.min_off_time_s, 180.0);
    donor
        .apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: Some(25.0),
            deadband_c: Some(1.0),
        })
        .expect("the event override applies");
    donor.core.hvac.thermostat_fsm.min_on_time_s = 15.0;
    donor.core.hvac.thermostat_fsm.min_off_time_s = 25.0;

    let state = donor
        .capture_continuity_state()
        .expect("the heat pump captures continuity");

    let mut replacement = ASHPHeater::new(cfg.clone());
    replacement.init(&cfg, &environment).unwrap();
    replacement.core.hvac.thermostat_fsm.mode_start_at = Some(now);
    replacement.core.hvac.thermostat_fsm.last_mode_switch_at = Some(now);
    replacement.core.hvac.thermostat_fsm.mode = ThermostatMode::Heating;
    replacement.core.hvac.runtime.duty_cycle = 0.8;
    replacement.core.hvac.runtime.plf_state = 0.4;
    replacement.core.hvac.runtime.startup.time_since_start_min = 4.5;
    replacement.core.hvac.runtime.startup.was_on = true;
    replacement.core.hvac.runtime.startup.reset_count = 7;
    replacement.core.hvac.runtime.time_at_current_speed_s = 300.0;
    replacement.core.hvac.runtime.last_speed_index = 1;
    replacement.core.hvac.runtime.last_speed_frac = 0.5;
    replacement.core.hvac.runtime.prev_zone_temp_c = Some(20.0);
    replacement.core.hvac.runtime.dr_setpoint_offset_c = 1.2;
    replacement.core.hvac.runtime.ideal_capacity_request_w = Some(0.0);
    replacement.core.hvac.runtime.heating_capacity_fractions = vec![0.5];
    replacement.core.hvac.runtime.cooling_capacity_fractions = vec![0.5];
    replacement.core.hvac.control.max_capacity_fraction = 0.3;
    replacement.core.hvac.force_ideal_capacity = true;
    replacement.core.hvac.control_forced_off = true;

    replacement.core.operating_mode = OperatingMode::Heating;
    replacement.core.run_time_s = 1_200.0;
    replacement.core.cycle_on_steps = 5;
    replacement.core.cycle_off_steps = 3;
    replacement.core.defrost_active = true;
    replacement.core.defrost_time_fraction = 0.2;
    replacement.core.defrost_accumulator_s = 123.0;
    replacement.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    replacement.core.defrost_cycle_tracker.accumulated_frost_s = 99.0;
    replacement.core.defrost_cycle_tracker.defrost_elapsed_s = 42.0;
    replacement.core.pan_heater_on = true;
    replacement.core.last_er_off_at = Some(now);
    replacement.core.er_was_on = true;
    replacement.core.prev_base_setpoint = 19.0;
    replacement.core.er_lockout_remaining_s = 600.0;
    replacement.core.prev_zone_temp_c = 20.0;
    replacement.core.er_soft_lockout = true;
    replacement.core.soft_lockout_elapsed_s = 30.0;
    replacement.core.step_er_allowed_by_lockout = true;
    replacement.core.last_backup_er_w = Some(1_000.0);
    replacement.core.crankcase_heater_w = 50.0;
    replacement.core.companion_compressor_rtf = 0.5;
    replacement.core.ideal_capacity_w = 2_500.0;
    replacement.core.ideal_capacity_signal_arrived = true;
    replacement.core.ctrl_load_fraction = 0.6;
    replacement.core.ctrl_duty_cycle = 0.5;
    replacement.core.ctrl_power_limit_w = 1_000.0;
    replacement.core.ctrl_mode_override = Some(OperatingMode::Off);
    replacement.core.dr_setpoint_offset_c = 1.2;
    replacement.core.dr_load_fraction = 0.5;
    replacement.core.dr_duty_cycle = 0.5;
    replacement.core.dr_duration_remaining_s = Some(120.0);
    replacement.core.dr_level = DRLevel::Critical;
    replacement.core.last_nominal_draw_w = Some(4_321.0);
    for (key, value) in [
        (tk::ELECTRIC_KW, 2.5),
        (tk::OPERATING_MODE, OperatingMode::Heating.as_code()),
        (tk::PART_LOAD_FACTOR, 0.4),
        (tk::MODE_DURATION_S, 120.0),
        (tk::STARTUP_MULTIPLIER, 0.7),
        (tk::DEFROST_ACTIVE, 1.0),
        (tk::HEATING_SETPOINT_C, 19.0),
    ] {
        replacement.core.telemetry.set(key, value);
    }

    replacement
        .apply_continuity_state(&state)
        .expect("compatible continuity applies");

    let fsm = &replacement.core.hvac.thermostat_fsm;
    assert_eq!(fsm.mode, ThermostatMode::Deadband);
    assert_eq!(fsm.mode_start_at, None);
    assert_eq!(fsm.last_mode_switch_at, None);
    assert_eq!(fsm.min_on_time_s, 120.0);
    assert_eq!(fsm.min_off_time_s, 180.0);
    assert_eq!(fsm.thermostat.hysteresis_c, 1.0);
    assert_eq!(fsm.effective_setpoints().heating_c, 21.0);
    assert_eq!(fsm.effective_setpoints().cooling_c, 26.0);
    assert_eq!(replacement.core.hvac.runtime.duty_cycle, 0.0);
    assert_eq!(replacement.core.hvac.runtime.plf_state, 1.0);
    assert_eq!(
        replacement.core.hvac.runtime.startup.time_since_start_min,
        0.0
    );
    assert!(!replacement.core.hvac.runtime.startup.was_on);
    assert_eq!(replacement.core.hvac.runtime.startup.reset_count, 0);
    assert_eq!(replacement.core.hvac.runtime.time_at_current_speed_s, 0.0);
    assert_eq!(replacement.core.hvac.runtime.last_speed_index, 0);
    assert_eq!(replacement.core.hvac.runtime.last_speed_frac, 0.0);
    assert_eq!(replacement.core.hvac.runtime.prev_zone_temp_c, None);
    assert_eq!(replacement.core.hvac.runtime.dr_setpoint_offset_c, 0.0);
    assert!(
        replacement
            .core
            .hvac
            .runtime
            .ideal_capacity_request_w
            .is_none()
    );
    assert!(
        replacement
            .core
            .hvac
            .runtime
            .heating_capacity_fractions
            .is_empty()
    );
    assert!(
        replacement
            .core
            .hvac
            .runtime
            .cooling_capacity_fractions
            .is_empty()
    );
    assert_eq!(replacement.core.hvac.control.max_capacity_fraction, 1.0);
    assert!(!replacement.core.hvac.force_ideal_capacity);
    assert!(!replacement.core.hvac.control_forced_off);

    assert_eq!(replacement.core.operating_mode, OperatingMode::Off);
    assert_eq!(replacement.core.run_time_s, 0.0);
    assert_eq!(replacement.core.cycle_on_steps, 0);
    assert_eq!(replacement.core.cycle_off_steps, 0);
    assert!(!replacement.core.defrost_active);
    assert_eq!(replacement.core.defrost_time_fraction, 0.0);
    assert_eq!(replacement.core.defrost_accumulator_s, 0.0);
    assert_eq!(
        replacement.core.defrost_cycle_tracker.state,
        DefrostCycleState::Accumulating
    );
    assert_eq!(
        replacement.core.defrost_cycle_tracker.accumulated_frost_s,
        0.0
    );
    assert_eq!(
        replacement.core.defrost_cycle_tracker.defrost_elapsed_s,
        0.0
    );
    assert!(!replacement.core.pan_heater_on);
    assert_eq!(replacement.core.last_er_off_at, None);
    assert!(!replacement.core.er_was_on);
    assert_eq!(replacement.core.prev_base_setpoint, 21.0);
    assert_eq!(replacement.core.er_lockout_remaining_s, 0.0);
    assert!(replacement.core.prev_zone_temp_c.is_nan());
    assert!(!replacement.core.er_soft_lockout);
    assert_eq!(replacement.core.soft_lockout_elapsed_s, 0.0);
    assert!(!replacement.core.step_er_allowed_by_lockout);
    assert_eq!(replacement.core.last_backup_er_w, None);
    assert_eq!(replacement.core.crankcase_heater_w, 0.0);
    assert_eq!(replacement.core.companion_compressor_rtf, 0.0);
    assert_eq!(replacement.core.ideal_capacity_w, 0.0);
    assert!(!replacement.core.ideal_capacity_signal_arrived);
    assert_eq!(replacement.core.ctrl_load_fraction, 1.0);
    assert_eq!(replacement.core.ctrl_duty_cycle, 1.0);
    assert_eq!(replacement.core.ctrl_power_limit_w, f64::INFINITY);
    assert_eq!(replacement.core.ctrl_mode_override, None);
    assert_eq!(replacement.core.dr_setpoint_offset_c, 0.0);
    assert_eq!(replacement.core.dr_load_fraction, 1.0);
    assert_eq!(replacement.core.dr_duty_cycle, 1.0);
    assert_eq!(replacement.core.dr_duration_remaining_s, None);
    assert_eq!(replacement.core.dr_level, DRLevel::Normal);
    assert_eq!(replacement.core.last_nominal_draw_w, None);

    for key in [
        tk::HEATING_SETPOINT_C,
        tk::COOLING_SETPOINT_C,
        tk::RUNTIME_HEATING_SETPOINT_C,
        tk::MIN_ON_TIME_S,
        tk::MIN_OFF_TIME_S,
        tk::MODE_DURATION_S,
        tk::TIME_SINCE_START_MIN,
        tk::STARTUP_MULTIPLIER,
        tk::DEFROST_ACCUMULATED_FROST_S,
        tk::DEFROST_ELAPSED_S,
    ] {
        let value = replacement
            .telemetry()
            .get(key)
            .unwrap_or_else(|| panic!("telemetry must carry {key}"));
        assert!(value.is_finite(), "{key} must be finite immediately");
    }
    assert_eq!(replacement.telemetry().get(tk::ELECTRIC_KW), Some(0.0));
    assert_eq!(
        replacement.telemetry().get(tk::OPERATING_MODE),
        Some(OperatingMode::Off.as_code())
    );
    assert_eq!(replacement.telemetry().get(tk::PART_LOAD_FACTOR), Some(1.0));
    assert_eq!(
        replacement.telemetry().get(tk::HEATING_SETPOINT_C),
        Some(21.0)
    );
    assert_eq!(replacement.telemetry().get(tk::MIN_ON_TIME_S), Some(120.0));
    assert_eq!(replacement.telemetry().get(tk::MIN_OFF_TIME_S), Some(180.0));
    assert_eq!(replacement.telemetry().get(tk::MODE_DURATION_S), Some(0.0));
    assert_eq!(
        replacement.telemetry().get(tk::STARTUP_MULTIPLIER),
        Some(1.0)
    );
    assert_eq!(replacement.telemetry().get(tk::DEFROST_ACTIVE), Some(0.0));
}
