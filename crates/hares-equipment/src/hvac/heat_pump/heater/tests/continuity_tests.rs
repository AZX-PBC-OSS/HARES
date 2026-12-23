use super::*;
use crate::hvac::ThermostatMode;
use crate::hvac::heat_pump::defrost::DefrostCycleState;

/// Preserved HVAC continuity on a heat-pump heater resets its elapsed cycle,
/// defrost, startup, and ER lockout timers while keeping the replacement's
/// configured short-cycle bounds and transferred thermostat state.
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

    donor.core.hvac.thermostat_fsm.mode = ThermostatMode::Heating;
    donor.core.hvac.thermostat_fsm.mode_start_at = Some(now);
    donor.core.hvac.thermostat_fsm.last_mode_switch_at = Some(now);
    donor.core.hvac.runtime.startup.time_since_start_min = 4.5;
    donor.core.hvac.runtime.startup.was_on = true;
    donor.core.hvac.runtime.startup.reset_count = 7;
    donor.core.hvac.runtime.time_at_current_speed_s = 300.0;
    donor.core.hvac.runtime.duty_cycle = 0.8;
    donor.core.run_time_s = 1_200.0;
    donor.core.cycle_on_steps = 5;
    donor.core.cycle_off_steps = 3;
    donor.core.defrost_active = true;
    donor.core.defrost_time_fraction = 0.2;
    donor.core.defrost_accumulator_s = 123.0;
    donor.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    donor.core.defrost_cycle_tracker.accumulated_frost_s = 99.0;
    donor.core.defrost_cycle_tracker.defrost_elapsed_s = 42.0;
    donor.core.pan_heater_on = true;
    donor.core.last_er_off_at = Some(now);
    donor.core.er_was_on = true;
    donor.core.prev_base_setpoint = 19.0;
    donor.core.er_lockout_remaining_s = 600.0;
    donor.core.prev_zone_temp_c = 20.0;
    donor.core.er_soft_lockout = true;
    donor.core.soft_lockout_elapsed_s = 30.0;
    donor.core.step_er_allowed_by_lockout = true;

    let state = donor
        .capture_continuity_state()
        .expect("the heat pump captures continuity");

    let mut replacement = ASHPHeater::new(cfg.clone());
    replacement.init(&cfg, &environment).unwrap();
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
    assert_eq!(fsm.effective_setpoints().cooling_c, 25.0);
    assert_eq!(replacement.core.hvac.runtime.duty_cycle, 0.0);
    assert_eq!(replacement.core.hvac.runtime.plf_state, 1.0);
    assert_eq!(
        replacement.core.hvac.runtime.startup.time_since_start_min,
        0.0
    );
    assert!(!replacement.core.hvac.runtime.startup.was_on);
    assert_eq!(replacement.core.hvac.runtime.startup.reset_count, 0);
    assert_eq!(replacement.core.hvac.runtime.time_at_current_speed_s, 0.0);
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
    assert_eq!(replacement.telemetry().get(tk::MIN_ON_TIME_S), Some(120.0));
    assert_eq!(replacement.telemetry().get(tk::MIN_OFF_TIME_S), Some(180.0));
    assert_eq!(replacement.telemetry().get(tk::MODE_DURATION_S), Some(0.0));
    assert_eq!(
        replacement.telemetry().get(tk::STARTUP_MULTIPLIER),
        Some(1.0)
    );
}
