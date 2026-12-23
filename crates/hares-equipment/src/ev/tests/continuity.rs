//! Behavioural coverage for EV first-law continuity across EVSE replacement.

use hares_types::{ControlSignal, EvConnectionState, PortSlots, telemetry_keys as tk};

use super::*;
use crate::EquipmentContinuityState;
use crate::der1547::{Der1547Category, Der1547Settings};

fn ev_with_config(config: EvConfig, env: &EnvironmentState) -> (Ev, EquipmentConfig) {
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), config)
        .expect("typed EV config");
    let mut ev = Ev::new(config.clone());
    ev.init(&config, env).expect("EV initializes");
    (ev, config)
}

fn l1_config() -> EvConfig {
    EvConfig {
        capacity_j: 60.0 * 3.6e6,
        charging_level: Some("L1".to_string()),
        max_charging_power_w: 1800.0,
        charger_capacity_va: Some(1800.0),
        initial_soc: Some(0.3),
        battery_temp_c: Some(20.0),
        heater_power_w: Some(0.0),
        v2l_enabled: Some(true),
        v2l_soc_reserve: Some(0.2),
        v2l_max_discharge_w: Some(3000.0),
        ..minimal_ev_config()
    }
}

fn l2_config() -> EvConfig {
    EvConfig {
        capacity_j: 60.0 * 3.6e6,
        charging_level: Some("L2".to_string()),
        max_charging_power_w: 7200.0,
        charger_capacity_va: Some(7200.0),
        initial_soc: Some(0.9),
        battery_temp_c: Some(5.0),
        heater_power_w: Some(0.0),
        v2l_enabled: Some(false),
        ..minimal_ev_config()
    }
}

fn cat2_settings() -> Der1547Settings {
    Der1547Settings {
        category: Some(Der1547Category::CatII),
        grid_code: None,
        overrides: None,
        volt_var: None,
        volt_watt: None,
        priority: None,
    }
}

fn cat2_volt_var_settings() -> Der1547Settings {
    Der1547Settings {
        volt_var: Some(Default::default()),
        ..cat2_settings()
    }
}

fn step_ev(ev: &mut Ev, env: &EnvironmentState, v_pu: f64, dt_s: u64) -> f64 {
    let mut stepped = env.clone();
    stepped.grid.voltage_pu = v_pu;
    let mut ports = PortSlots::default();
    ev.step(&stepped, Duration::from_secs(dt_s), &mut ports)
        .expect("EV steps");
    ports.electrical.net_active_w()
}

#[test]
fn l1_to_l2_upgrade_transfers_vehicle_state_and_adopts_new_evse_hardware() {
    let env = sample_env();
    let (mut donor, _) = ev_with_config(l1_config(), &env);
    // Charge one donor step so the checkpoint carries a live SOC, pack
    // temperature, flows, and degradation state beyond its init values.
    let donor_charge_w = step_ev(&mut donor, &env, 1.0, 900);
    assert!(donor_charge_w > 0.0, "the L1 donor charges");
    assert_eq!(donor.connection_state, EvConnectionState::HomePluggedIn);
    let donor_soc = donor.soc;
    let donor_temp = donor.battery_temp_c;
    let donor_degradation = donor.degradation.clone();
    let donor_rainflow = donor.rainflow.clone();
    let donor_day = donor.last_daily_update_day;

    let (mut replacement, _) = ev_with_config(l2_config(), &env);
    let state = donor.capture_continuity_state().expect("EV captures");
    replacement
        .apply_continuity_state(&state)
        .expect("L1 to L2 preserve applies");

    assert_eq!(replacement.soc.to_bits(), donor_soc.to_bits());
    assert_eq!(replacement.battery_temp_c.to_bits(), donor_temp.to_bits());
    assert_eq!(replacement.connection_state, donor.connection_state);
    assert_eq!(replacement.degradation, donor_degradation);
    assert_eq!(replacement.rainflow, donor_rainflow);
    assert_eq!(replacement.last_daily_update_day, donor_day);
    assert_eq!(
        replacement.telemetry().get(tk::SOC).expect("soc").to_bits(),
        donor_soc.to_bits()
    );

    // New EVSE hardware comes from the replacement config, not the donor.
    assert_eq!(replacement.rated_power_w.to_bits(), 7200.0_f64.to_bits());
    assert_eq!(replacement.charging_level, ChargingLevel::L2);
    assert_eq!(
        replacement.charger_capacity_va.to_bits(),
        7200.0_f64.to_bits()
    );
    assert!(
        !replacement.v2l_enabled,
        "V2L hardware comes from the replacement config"
    );
    assert_eq!(
        replacement.inverter_capacity_va(),
        Some(7200.0),
        "the replacement's charger apparent rating survives the transfer"
    );

    // The upgraded EVSE charges at L2 rate immediately on the next step.
    let charge_w = step_ev_with_temp(&mut replacement, &env, 1.0, 900);
    assert!(
        charge_w > 5000.0,
        "the upgraded EVSE must charge at the L2 rate, not the donor's L1 rate; got {charge_w} W"
    );
}

fn step_ev_with_temp(ev: &mut Ev, env: &EnvironmentState, v_pu: f64, dt_s: u64) -> f64 {
    // Reconcile the pack to a warm temp so the cold-charge cutoff does not
    // gate the L2 rating assertion.
    ev.battery_temp_c = 25.0;
    step_ev(ev, env, v_pu, dt_s)
}

#[test]
fn ev_capacity_change_conserves_stored_energy_with_a_fresh_degradation_anchor() {
    let env = sample_env();
    let donor_config = EvConfig {
        capacity_j: 60.0 * 3.6e6,
        initial_soc: Some(0.4),
        battery_temp_c: Some(20.0),
        heater_power_w: Some(0.0),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (mut donor, _) = ev_with_config(donor_config, &env);
    donor.degradation.capacity_fade = 0.25;
    donor.degradation.reset_day_tracking(donor.soc);
    donor.rainflow.push(0.4);
    donor.rainflow.push(0.3);
    let donor_nominal = donor.degradation_adjusted_capacity_j();

    let replacement_config = EvConfig {
        capacity_j: 30.0 * 3.6e6,
        initial_soc: Some(0.9),
        battery_temp_c: Some(20.0),
        heater_power_w: Some(0.0),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (mut replacement, _) = ev_with_config(replacement_config, &env);
    let expected_soc = (donor.soc * donor_nominal) / replacement.battery_capacity_j_rated;
    let state = donor.capture_continuity_state().expect("captured");
    replacement
        .apply_continuity_state(&state)
        .expect("capacity-changed EV preserve applies");

    assert!(
        (replacement.soc - expected_soc).abs() <= 1e-15,
        "expected conserved SOC {expected_soc}, got {}",
        replacement.soc
    );
    assert_eq!(
        replacement.degradation.capacity_fade_fraction().to_bits(),
        0.0_f64.to_bits(),
        "capacity change anchors fresh degradation"
    );
    assert_eq!(
        replacement.rainflow.total_cycles().to_bits(),
        0.0_f64.to_bits(),
        "capacity change anchors fresh rainflow"
    );
}

#[test]
fn ev_capacity_change_with_out_of_range_conserved_soc_fails_closed() {
    let env = sample_env();
    let donor_config = EvConfig {
        capacity_j: 60.0 * 3.6e6,
        initial_soc: Some(0.9),
        battery_temp_c: Some(20.0),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (donor, _) = ev_with_config(donor_config, &env);
    let replacement_config = EvConfig {
        capacity_j: 30.0 * 3.6e6,
        initial_soc: Some(0.5),
        battery_temp_c: Some(20.0),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (mut replacement, _) = ev_with_config(replacement_config, &env);
    let before = replacement.save_state().expect("checkpoint before");
    let state = donor.capture_continuity_state().expect("captured");
    let err = replacement
        .apply_continuity_state(&state)
        .expect_err("out-of-range conserved EV SOC fails closed");
    assert!(err.to_string().contains("SOC"), "{err}");
    assert_eq!(replacement.save_state().expect("checkpoint after"), before);
}

#[test]
fn ev_capacity_change_with_non_finite_conserved_soc_fails_closed() {
    let env = sample_env();
    let donor_config = EvConfig {
        capacity_j: 60.0 * 3.6e6,
        initial_soc: Some(0.9),
        battery_temp_c: Some(20.0),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (donor, _) = ev_with_config(donor_config, &env);
    let replacement_config = EvConfig {
        capacity_j: f64::MIN_POSITIVE,
        initial_soc: Some(0.5),
        battery_temp_c: Some(20.0),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (mut replacement, _) = ev_with_config(replacement_config, &env);
    let before = replacement.save_state().expect("checkpoint before");
    let state = donor.capture_continuity_state().expect("captured");
    let err = replacement
        .apply_continuity_state(&state)
        .expect_err("overflowing conserved EV SOC fails closed");
    assert!(err.to_string().contains("not finite"), "{err}");
    assert_eq!(replacement.save_state().expect("checkpoint after"), before);
}

#[test]
fn ev_chemistry_change_fails_closed_atomically() {
    let env = sample_env();
    let donor_config = EvConfig {
        chemistry: Some("nmc".to_string()),
        initial_soc: Some(0.4),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (donor, _) = ev_with_config(donor_config, &env);
    let replacement_config = EvConfig {
        chemistry: Some("lfp".to_string()),
        initial_soc: Some(0.9),
        max_charging_power_w: 7200.0,
        ..minimal_ev_config()
    };
    let (mut replacement, _) = ev_with_config(replacement_config, &env);
    let before = replacement.save_state().expect("checkpoint before");
    let state = donor.capture_continuity_state().expect("captured");
    let err = replacement
        .apply_continuity_state(&state)
        .expect_err("chemistry change fails closed");
    assert!(err.to_string().contains("chemistry"), "{err}");
    assert_eq!(replacement.save_state().expect("checkpoint after"), before);
}

#[test]
fn ev_infeasible_soc_bounds_and_bad_soc_fail_closed_atomically() {
    let env = sample_env();
    let (donor, _) = ev_with_config(l1_config(), &env);
    let (mut replacement, _) = ev_with_config(l2_config(), &env);
    let before = replacement.save_state().expect("checkpoint before");

    let EquipmentContinuityState::Ev(mut state) =
        donor.capture_continuity_state().expect("captured")
    else {
        panic!("EV captures an EV state");
    };
    state.checkpoint.power_setpoint_min_soc = Some(0.9);
    state.checkpoint.power_setpoint_max_soc = Some(0.1);
    let err = replacement
        .apply_continuity_state(&EquipmentContinuityState::Ev(state.clone()))
        .expect_err("inverted SOC bounds fail closed");
    assert!(err.to_string().contains("SOC bounds"), "{err}");
    assert_eq!(replacement.save_state().expect("checkpoint after"), before);

    state.checkpoint.power_setpoint_min_soc = None;
    state.checkpoint.power_setpoint_max_soc = None;
    state.checkpoint.soc = 1.5;
    let err = replacement
        .apply_continuity_state(&EquipmentContinuityState::Ev(state))
        .expect_err("out-of-range SOC fails closed");
    assert!(err.to_string().contains("SOC"), "{err}");
    assert_eq!(replacement.save_state().expect("checkpoint after"), before);
}

fn tripped_donor_ev(env: &EnvironmentState) -> Ev {
    let config = EvConfig {
        der_1547: Some(cat2_settings()),
        v2g_enabled: Some(true),
        v2l_enabled: Some(true),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5000.0),
        v2l_soc_reserve: Some(0.2),
        v2l_max_discharge_w: Some(3000.0),
        initial_soc: Some(0.8),
        max_charging_power_w: 5000.0,
        charger_capacity_va: Some(5000.0),
        heater_power_w: Some(0.0),
        battery_temp_c: Some(25.0),
        ..minimal_ev_config()
    };
    let (mut ev, _) = ev_with_config(config, env);
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("V2G setpoint");
    step_ev(&mut ev, env, 0.6, 60);
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the sustained sag trips the EV's DER 1547 layer"
    );
    ev
}

fn ev_config_with_der(der: Option<Der1547Settings>) -> EvConfig {
    EvConfig {
        der_1547: der,
        v2g_enabled: Some(true),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5000.0),
        initial_soc: Some(0.4),
        max_charging_power_w: 7200.0,
        charger_capacity_va: Some(7200.0),
        heater_power_w: Some(0.0),
        battery_temp_c: Some(25.0),
        ..minimal_ev_config()
    }
}

#[test]
fn latched_der_1547_trip_cannot_be_removed_by_an_ev_replacement() {
    let env = sample_env();
    let donor = tripped_donor_ev(&env);
    let state = donor.capture_continuity_state().expect("captured");

    let (mut dropping, _) = ev_with_config(ev_config_with_der(None), &env);
    let before = dropping.save_state().expect("checkpoint before");
    let err = dropping
        .apply_continuity_state(&state)
        .expect_err("dropping the tripped DER layer fails closed");
    let text = err.to_string();
    assert!(
        text.contains("der_1547") && text.contains("tripped"),
        "rejection names the latched DER layer: {text}"
    );
    assert_eq!(dropping.save_state().expect("checkpoint after"), before);

    // A replacement that keeps the layer takes over the latched trip.
    let (mut retaining, _) = ev_with_config(ev_config_with_der(Some(cat2_settings())), &env);
    retaining
        .apply_continuity_state(&state)
        .expect("a replacement that keeps the DER layer preserves the trip");
    assert_eq!(
        retaining.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the latched trip survives the replacement"
    );
}

#[test]
fn untripped_der_layer_can_be_dropped_after_reactive_operation() {
    let env = sample_env();
    let (mut donor, _) = ev_with_config(ev_config_with_der(Some(cat2_volt_var_settings())), &env);
    step_ev(&mut donor, &env, 1.0, 60);
    assert_eq!(donor.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
    assert_eq!(
        donor.telemetry().get(tk::Q_SOURCE),
        Some(4.0),
        "the donor stepped with its Volt-VAR authority online"
    );

    let state = donor.capture_continuity_state().expect("captured");
    let (mut replacement, _) = ev_with_config(ev_config_with_der(None), &env);
    replacement
        .apply_continuity_state(&state)
        .expect("an untripped DER layer can be dropped after reactive operation");
    assert!(replacement.der1547.is_none());
    assert_eq!(
        replacement.telemetry().get(tk::Q_SOURCE),
        Some(0.0),
        "removing Volt-VAR restores the unity-power-factor source"
    );
}

#[test]
fn volt_var_layer_can_be_added_after_reactive_operation() {
    let env = sample_env();
    let donor_config = EvConfig {
        power_factor: Some(0.9),
        ..ev_config_with_der(None)
    };
    let (mut donor, _) = ev_with_config(donor_config, &env);
    step_ev(&mut donor, &env, 1.0, 60);
    assert_eq!(donor.telemetry().get(tk::Q_SOURCE), Some(2.0));

    let state = donor.capture_continuity_state().expect("captured");
    let (mut replacement, _) =
        ev_with_config(ev_config_with_der(Some(cat2_volt_var_settings())), &env);
    replacement
        .apply_continuity_state(&state)
        .expect("a replacement can add an untripped Volt-VAR layer");
    assert!(replacement.der1547.is_some());
    assert_eq!(replacement.telemetry().get(tk::Q_SOURCE), Some(4.0));
}

#[test]
fn unlatched_donor_der_layer_is_dropped_when_the_replacement_configures_none() {
    let env = sample_env();
    let (donor, _) = ev_with_config(ev_config_with_der(Some(cat2_settings())), &env);
    assert!(donor.der1547.is_some());
    let state = donor.capture_continuity_state().expect("captured");
    let (mut replacement, _) = ev_with_config(ev_config_with_der(None), &env);
    replacement
        .apply_continuity_state(&state)
        .expect("an untripped DER layer can be left off by replacement config");
    assert!(
        replacement.der1547.is_none(),
        "the replacement's unconfigured DER layer must not be resurrected from the donor"
    );
}
