//! Behavioural tests for the EV autonomous voltage response, reactive
//! arbitration, three-way capability split, live DER reconfiguration, and
//! checkpointed DER state.

use std::time::Duration;

use hares_physics::constants::IEEE1547_FW_DEADBAND_OF_HZ;
use hares_types::{InverterPriority, OperatingMode, PortSlots, telemetry_keys as tk};

use super::*;
use crate::der1547::{Der1547Category, Der1547Overrides, Der1547Settings, GridCode};
use crate::der1547_voltage::{ReactiveControlMode, VoltVarSettings, VoltWattSettings};
use crate::{Der1547Technology, DerUpdate, Equipment, EquipmentConfig, ResolvedDer1547};

fn instant_volt_var() -> VoltVarSettings {
    VoltVarSettings {
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    }
}

fn instant_volt_watt() -> VoltWattSettings {
    VoltWattSettings {
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    }
}

fn category_iii(
    volt_var: Option<VoltVarSettings>,
    volt_watt: Option<VoltWattSettings>,
    priority: Option<InverterPriority>,
) -> Der1547Settings {
    Der1547Settings {
        category: Some(Der1547Category::CatIII),
        grid_code: None,
        overrides: None,
        volt_var,
        volt_watt,
        priority,
    }
}

fn der_ev(
    v2g: bool,
    v2l: bool,
    der_1547: Option<Der1547Settings>,
    configure: impl FnOnce(&mut EvConfig),
) -> (Ev, EnvironmentState) {
    let mut cfg = EvConfig {
        der_1547,
        v2g_enabled: Some(v2g),
        v2l_enabled: Some(v2l),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5_000.0),
        v2l_soc_reserve: Some(0.2),
        v2l_max_discharge_w: Some(3_000.0),
        initial_soc: Some(0.8),
        max_charging_power_w: 5_000.0,
        charger_capacity_va: Some(5_000.0),
        heater_power_w: Some(0.0),
        battery_temp_c: Some(25.0),
        ..minimal_ev_config()
    };
    configure(&mut cfg);
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let env = sample_env();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).expect("the EV initializes");
    (ev, env)
}

fn ev_init_error(v2g: bool, v2l: bool, der_1547: Der1547Settings) -> String {
    let cfg = EvConfig {
        der_1547: Some(der_1547),
        v2g_enabled: Some(v2g),
        v2l_enabled: Some(v2l),
        max_charging_power_w: 5_000.0,
        charger_capacity_va: Some(5_000.0),
        ..minimal_ev_config()
    };
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env())
        .expect_err("the invalid capability configuration is refused")
        .to_string()
}

fn step_at(ev: &mut Ev, env: &EnvironmentState, v_pu: f64, dt_s: u64) -> (f64, f64) {
    let mut stepped = env.clone();
    stepped.grid.voltage_pu = v_pu;
    let mut ports = PortSlots::default();
    ev.step(&stepped, Duration::from_secs(dt_s), &mut ports)
        .expect("the EV steps");
    (
        ports.electrical.net_active_w(),
        ports.electrical.reactive_power_var,
    )
}

fn power_setpoint(active_power_w: f64) -> ControlSignal {
    ControlSignal::PowerSetpoint {
        active_power_w,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    }
}

/// A tripped EV delivers zero reactive power, and an outage island V2L
/// export still operates after the trip clears through its enter-service
/// path.
#[test]
fn a_tripped_ev_delivers_zero_vars_and_outage_island_v2l_still_exports() {
    let (mut ev, env) = der_ev(true, true, Some(cat2_settings()), |cfg| {
        cfg.charger_capacity_va = Some(20_000.0);
    });
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let (_p, q) = step_at(&mut ev, &env, 1.0, 60);
    approx_eq(q, 1_000.0);

    ev.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (p, q) = step_at(&mut ev, &env, 0.6, 60);
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the sustained sag trips the export inverter"
    );
    approx_eq(p, 0.0);
    approx_eq(q, 0.0);
    approx_eq(ev.telemetry().get("reactive_power_kvar").unwrap(), 0.0);

    let mut island = env.clone();
    island.grid.voltage_pu = 0.0;
    island.grid.island_bus_voltage_pu = Some(1.0);
    let mut ports = PortSlots::default();
    ev.step(&island, Duration::from_secs(900), &mut ports)
        .expect("the island step runs");
    assert!(
        ports.electrical.generation_power_w < -2_900.0,
        "the outage island V2L export still delivers after the trip clears, got {}",
        ports.electrical.generation_power_w
    );
}

/// Volt-VAR is an export function even while the vehicle charges: a
/// sustained excursion trips that function and zeroes its vars without
/// interrupting the load-side charge leg.
#[test]
fn volt_var_trips_during_charging_without_interrupting_the_charge_leg() {
    let settings = Der1547Settings {
        category: Some(Der1547Category::CatII),
        grid_code: None,
        overrides: None,
        volt_var: Some(instant_volt_var()),
        volt_watt: None,
        priority: None,
    };
    let (mut ev, env) = der_ev(true, false, Some(settings), |cfg| {
        cfg.initial_soc = Some(0.5);
    });
    ev.apply_control(&power_setpoint(2_000.0)).unwrap();

    let (p_w, q_var) = step_at(&mut ev, &env, 0.6, 900);

    approx_eq(p_w, 2_000.0);
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the sustained sag trips the reactive export function"
    );
    approx_eq(q_var, 0.0);
}

/// An outage ends a ride-through disturbance even when the EV is charging
/// rather than exporting. A later sag starts a fresh clearing window.
#[test]
fn an_outage_resets_ride_through_while_the_ev_is_charging() {
    let settings = Der1547Settings {
        category: Some(Der1547Category::CatII),
        grid_code: None,
        overrides: None,
        volt_var: Some(instant_volt_var()),
        volt_watt: None,
        priority: None,
    };
    let (mut ev, env) = der_ev(true, false, Some(settings), |cfg| {
        cfg.initial_soc = Some(0.5);
    });
    ev.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (_p, _q) = step_at(&mut ev, &env, 0.6, 5);
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));

    let mut outage = env.clone();
    outage.grid.voltage_pu = 0.0;
    step_at(&mut ev, &outage, 0.0, 60);
    let (_p, _q) = step_at(&mut ev, &env, 0.6, 5);

    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(0.0),
        "the post-outage excursion must not inherit the pre-outage timer"
    );
    approx_eq(ev.telemetry().get(tk::DER1547_RIDE_THROUGH_S).unwrap(), 5.0);
}

/// A custom storage profile keeps governing the charge leg while its new
/// voltage-response protection advances on the same step.
#[test]
fn custom_storage_frequency_response_still_governs_charging_with_volt_var() {
    let settings = Der1547Settings {
        category: None,
        grid_code: Some(GridCode::Custom),
        overrides: Some(Der1547Overrides {
            nominal_freq_hz: Some(60.0),
            uv1_v: Some(0.70),
            uv1_s: Some(10.0),
            uv2_v: Some(0.45),
            uv2_s: Some(0.16),
            ov1_v: Some(1.10),
            ov1_s: Some(2.0),
            ov2_v: Some(1.20),
            ov2_s: Some(0.16),
            uf1_hz: Some(58.5),
            uf1_s: Some(300.0),
            uf2_hz: Some(56.5),
            uf2_s: Some(0.16),
            of1_hz: Some(61.2),
            of1_s: Some(300.0),
            of2_hz: Some(62.0),
            of2_s: Some(0.16),
            fw_db_of_hz: Some(0.20),
            fw_db_uf_hz: Some(0.20),
            fw_k_of: Some(0.05),
            fw_k_uf: Some(0.05),
            es_v_low_pu: Some(0.85),
            es_v_high_pu: Some(1.10),
            es_f_low_hz: Some(59.5),
            es_f_high_hz: Some(60.1),
            es_delay_s: Some(60.0),
            fw_of_ref: None,
        }),
        volt_var: Some(VoltVarSettings {
            v1_pu: Some(0.90),
            v2_pu: Some(0.97),
            v3_pu: Some(1.03),
            v4_pu: Some(1.10),
            q1_pu: Some(0.40),
            q2_pu: Some(0.0),
            q3_pu: Some(0.0),
            q4_pu: Some(-0.40),
            open_loop_response_time_s: Some(0.0),
            q_at_night: Some(true),
        }),
        volt_watt: None,
        priority: None,
    };
    let (mut ev, env) = der_ev(true, false, Some(settings.clone()), |cfg| {
        cfg.initial_soc = Some(0.5);
    });
    ev.apply_control(&power_setpoint(3_000.0)).unwrap();
    let mut low_f = env;
    low_f.grid.frequency_hz = 59.0;

    let (p_w, q_var) = step_at(&mut ev, &low_f, 1.0, 60);

    let expected_w = 3_000.0 - (0.8 / (60.0 * 0.05)) * 5_000.0;
    approx_eq(p_w, expected_w);
    approx_eq(q_var, 0.0);
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));

    // Tripping the export function must not disable the independent charge
    // leg's frequency response. The same excursion therefore removes the
    // same active power while the export trip remains latched.
    ev.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (_p, _q) = step_at(&mut ev, &low_f, 0.6, 900);
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    ev.apply_control(&power_setpoint(3_000.0)).unwrap();
    let (p_w, _q) = step_at(&mut ev, &low_f, 1.0, 60);
    approx_eq(p_w, expected_w);
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    approx_eq(
        ev.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap(),
        (3_000.0 - expected_w) / 5_000.0,
    );

    // The charge-leg anchor is live state while the export is tripped, so
    // the state produced above must also survive a checkpoint round trip.
    let state = ev.save_state().expect("the tripped charge state saves");
    let (mut restored, _) = der_ev(true, false, Some(settings), |_| {});
    restored
        .load_state(&state)
        .expect("the tripped charge state restores");
    assert_eq!(restored.save_state().expect("the state saves"), state);
}

/// The storage Volt-VAR curve governs the EV's reactive output across the
/// standard's voltage band, reports the IEEE per-unit request, and sources
/// reactive power from Volt-VAR.
#[test]
fn volt_var_governs_home_reactive_output_across_the_band() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    for (v_pu, expected_injection_pu) in [
        (0.92, 0.44),
        (0.95, 0.22),
        (1.0, 0.0),
        (1.05, -0.22),
        (1.08, -0.44),
    ] {
        let (p_w, q_var) = step_at(&mut ev, &env, v_pu, 60);
        approx_eq(p_w, 0.0);
        approx_eq(q_var, -expected_injection_pu * 5_000.0);
        approx_eq(
            ev.telemetry().get(tk::DER1547_VV_Q_PU).unwrap(),
            expected_injection_pu,
        );
        approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
    }
}

/// The open-loop response time shapes the Volt-VAR request, an exact QSTS
/// response time applies its curve in the same step, and a long step settles
/// on the curve.
#[test]
fn the_volt_var_response_lags_by_the_open_loop_response_time() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(VoltVarSettings::default()), None, None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    let alpha = -libm::expm1(-std::f64::consts::LN_10 / 5.0);
    let (_p, first_q) = step_at(&mut ev, &env, 1.08, 1);
    approx_eq(first_q, alpha * 2_200.0);
    let (_p, settled_q) = step_at(&mut ev, &env, 1.08, 900);
    approx_eq(settled_q, 2_200.0);

    let (mut instant, instant_env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    instant.apply_control(&power_setpoint(0.0)).unwrap();
    let (_p, q_var) = step_at(&mut instant, &instant_env, 1.08, 1);
    approx_eq(q_var, 2_200.0);
}

/// A HomePlugged-in bidirectional EV stays grid-connected for Volt-VAR at
/// zero active power, while Disconnected and AwayPluggedIn deliver zero Q
/// and away charging stays ungoverned by the home voltage response.
#[test]
fn home_plugged_in_ev_is_reactive_around_the_clock_and_off_grid_states_are_zero() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(
            Some(instant_volt_var()),
            Some(instant_volt_watt()),
            None,
        )),
        |_| {},
    );
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    let (_p, q) = step_at(&mut ev, &env, 1.08, 60);
    approx_eq(q, 2_200.0);

    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let (_p, q) = step_at(&mut ev, &env, 1.08, 60);
    approx_eq(q, 0.0);
    approx_eq(ev.telemetry().get(tk::DER1547_VV_Q_PU).unwrap(), 0.0);
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 0.0);

    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::EvAwayCharge { power_w: 3_000.0 })
        .unwrap();
    let (_p, q) = step_at(&mut ev, &env, 1.08, 60);
    approx_eq(q, 0.0);
    approx_eq(ev.telemetry().get("away_charge_power_kw").unwrap(), 3_000.0);
    approx_eq(ev.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.0);
}

/// A release returns reactive control to the Volt-VAR curve from the last
/// delivered reactive power, ramping through the profile's open-loop
/// response time; Volt-Watt remains active throughout.
#[test]
fn a_release_transfers_bumplessly_into_volt_var_and_power_factor() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(
            Some(VoltVarSettings::default()),
            Some(instant_volt_watt()),
            None,
        )),
        |_| {},
    );
    ev.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (_p, _q) = step_at(&mut ev, &env, 1.0, 60);

    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 3_000.0 })
        .unwrap();
    let (p_w, delivered_q) = step_at(&mut ev, &env, 1.08, 60);
    approx_eq(p_w, 2_000.0);
    approx_eq(delivered_q, 3_000.0);
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 1.0);
    approx_eq(ev.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);

    ev.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (p_after_w, transferred_q) = step_at(&mut ev, &env, 1.08, 1);
    let alpha = -libm::expm1(-std::f64::consts::LN_10 / 5.0);
    let target_q = 2_200.0;
    approx_eq(p_after_w, 2_000.0);
    approx_eq(
        transferred_q,
        delivered_q + alpha * (target_q - delivered_q),
    );
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
    approx_eq(ev.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);

    ev.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();
    let (p_pf_w, pf_q) = step_at(&mut ev, &env, 1.08, 60);
    approx_eq(p_pf_w, 2_000.0);
    let expected_pf_q = 2_000.0 * libm::tan(libm::acos(0.8));
    approx_eq(pf_q, expected_pf_q);
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);

    ev.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (_p, pf_released_q) = step_at(&mut ev, &env, 1.08, 1);
    approx_eq(
        pf_released_q,
        expected_pf_q + alpha * (target_q - expected_pf_q),
    );
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
}

/// Without a Volt-VAR curve, `ReactiveModeRelease` restores the configured
/// displacement power factor baseline and `q_source` names each authority.
#[test]
fn reactive_release_restores_the_baseline_power_factor_and_sources() {
    let (mut ev, env) = der_ev(false, false, None, |cfg| {
        cfg.power_factor = Some(0.9);
        cfg.charger_capacity_va = Some(20_000.0);
    });
    ev.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (_p, baseline_q) = step_at(&mut ev, &env, 1.0, 60);
    let baseline_expected = 2_000.0 * libm::tan(libm::acos(0.9));
    approx_eq(baseline_q, baseline_expected);
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);

    ev.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();
    let (_p, commanded_q) = step_at(&mut ev, &env, 1.0, 60);
    approx_eq(commanded_q, 2_000.0 * libm::tan(libm::acos(0.8)));
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);

    ev.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (_p, restored_q) = step_at(&mut ev, &env, 1.0, 60);
    approx_eq(restored_q, baseline_expected);
    approx_eq(ev.resolved_zip().expect("reactive ZIP").pf, 0.9);

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 2_000.0,
        reactive_power_var: Some(750.0),
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let (_p, q_var) = step_at(&mut ev, &env, 1.0, 60);
    approx_eq(q_var, 750.0);
    approx_eq(ev.telemetry().get(tk::Q_SOURCE).unwrap(), 3.0);
}

/// The pre-commit VA circle honours Watt, Var, and Cpf priorities before
/// the pack energy commits, and the SOC change matches the curtailed active
/// power exactly (no double curtailment).
#[test]
fn precommit_circle_enforces_each_inverter_priority_before_the_energy_commit() {
    let charge_case = |priority_signal: Option<InverterPriority>,
                       settings_priority: Option<InverterPriority>| {
        let (mut ev, env) = der_ev(
            true,
            false,
            Some(category_iii(
                Some(instant_volt_var()),
                None,
                settings_priority,
            )),
            |cfg| {
                cfg.initial_soc = Some(0.5);
            },
        );
        if let Some(priority) = priority_signal {
            ev.apply_control(&ControlSignal::InverterPriorityMode { priority })
                .unwrap();
        }
        ev.apply_control(&power_setpoint(4_000.0)).unwrap();
        ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 4_000.0 })
            .unwrap();
        let capacity_j = ev.battery_capacity_j;
        let soc_before = ev.soc;
        let (p_w, q_var) = step_at(&mut ev, &env, 1.0, 60);
        let soc_delta = ev.soc - soc_before;
        let expected_delta = p_w * 0.9 * 60.0 / capacity_j;
        assert!(
            (soc_delta - expected_delta).abs() < 1e-12,
            "SOC energy must follow the curtailed active power: {soc_delta} vs {expected_delta}"
        );
        (p_w, q_var)
    };

    // The default priority is Var with a Volt-VAR curve: Q is held and
    // active power yields to the circle.
    let (p_w, q_var) = charge_case(None, None);
    approx_eq(p_w, 3_000.0);
    approx_eq(q_var, 4_000.0);

    // An explicit profile priority wins over the Volt-VAR default.
    let (p_w, q_var) = charge_case(None, Some(InverterPriority::Watt));
    approx_eq(p_w, 4_000.0);
    approx_eq(q_var, 3_000.0);

    // A runtime priority pin wins over the profile default.
    let (p_w, q_var) = charge_case(Some(InverterPriority::Watt), None);
    approx_eq(p_w, 4_000.0);
    approx_eq(q_var, 3_000.0);

    // Cpf scales the overloaded pair to the apparent-power rating.
    let (p_w, q_var) = charge_case(Some(InverterPriority::Cpf), None);
    let corner = 5_000.0 / libm::sqrt(2.0);
    approx_eq(p_w, corner);
    approx_eq(q_var, corner);
    assert!((p_w * p_w + q_var * q_var - 25_000_000.0).abs() < 1e-3);

    // Discharge symmetry: Var priority curtailed active export before the
    // pack energy committed.
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |cfg| {
            cfg.initial_soc = Some(0.8);
        },
    );
    ev.apply_control(&power_setpoint(-4_000.0)).unwrap();
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 4_000.0 })
        .unwrap();
    let capacity_j = ev.battery_capacity_j;
    let soc_before = ev.soc;
    let (p_w, q_var) = step_at(&mut ev, &env, 1.0, 60);
    approx_eq(p_w, -3_000.0);
    approx_eq(q_var, 4_000.0);
    let soc_delta = soc_before - ev.soc;
    let expected_delta = 3_000.0 / 0.9 * 60.0 / capacity_j;
    assert!(
        (soc_delta - expected_delta).abs() < 1e-12,
        "discharge SOC energy must follow the curtailed export: {soc_delta} vs {expected_delta}"
    );
}

/// An explicit Watt-priority profile selects the pre-commit circle even
/// without a voltage curve, just as the equivalent runtime priority pin
/// does. The pack commits only the active power the inverter can deliver.
#[test]
fn an_explicit_watt_priority_profile_limits_charge_before_the_energy_commit() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(None, None, Some(InverterPriority::Watt))),
        |cfg| {
            cfg.initial_soc = Some(0.5);
            cfg.max_charging_power_w = 7_200.0;
        },
    );
    ev.apply_control(&power_setpoint(7_200.0)).unwrap();
    let capacity_j = ev.battery_capacity_j;
    let soc_before = ev.soc;

    let (p_w, q_var) = step_at(&mut ev, &env, 1.0, 60);

    approx_eq(p_w, 5_000.0);
    approx_eq(q_var, 0.0);
    let expected_delta = 5_000.0 * 0.9 * 60.0 / capacity_j;
    assert!(
        ((ev.soc - soc_before) - expected_delta).abs() < 1e-12,
        "SOC must follow the inverter-limited charge, got {} vs {expected_delta}",
        ev.soc - soc_before
    );
}

/// Signed storage Volt-Watt preserves an already-commanded charge while
/// capping export at zero, and a custom negative `p2_pu` requests charging
/// within the charge rating and SOC headroom.
#[test]
fn signed_storage_volt_watt_preserves_charging_and_requests_charging() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(None, Some(instant_volt_watt()), None)),
        |cfg| {
            cfg.initial_soc = Some(0.5);
        },
    );
    ev.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (p_charge, _q) = step_at(&mut ev, &env, 1.10, 60);
    approx_eq(p_charge, 2_000.0);
    approx_eq(ev.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.0);

    ev.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (p_discharge, _q) = step_at(&mut ev, &env, 1.10, 60);
    approx_eq(p_discharge, 0.0);

    let charging_watt = VoltWattSettings {
        p2_pu: Some(-1.0),
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    };
    let (mut request, request_env) = der_ev(
        true,
        false,
        Some(category_iii(None, Some(charging_watt.clone()), None)),
        |cfg| {
            cfg.initial_soc = Some(0.5);
            cfg.max_charging_power_w = 2_000.0;
        },
    );
    let soc_before = request.soc;
    let (p_w, _q) = step_at(&mut request, &request_env, 1.10, 60);
    approx_eq(p_w, 2_000.0);
    assert!(
        request.soc > soc_before,
        "the pack charges from the request"
    );
    approx_eq(
        request.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(),
        -0.4,
    );

    request.soc = 0.999;
    let soc_near_full = request.soc;
    let (p_limited, _q) = step_at(&mut request, &request_env, 1.10, 3_600);
    assert!(
        p_limited > 0.0 && p_limited < 2_000.0,
        "SOC headroom bounds the requested charge: {p_limited} W"
    );
    assert!(request.soc <= 1.0 + 1e-12);
    assert!(request.soc > soc_near_full);
}

/// A negative Volt-Watt coordinate scales by the charge rating, not by a
/// smaller export rating: the two legs have independent nameplate bounds.
#[test]
fn negative_p2_uses_the_charge_rating_when_it_exceeds_the_export_rating() {
    let charging_watt = VoltWattSettings {
        p2_pu: Some(-1.0),
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    };
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(None, Some(charging_watt), None)),
        |cfg| {
            cfg.initial_soc = Some(0.5);
            cfg.max_charging_power_w = 10_000.0;
            cfg.charger_capacity_va = Some(10_000.0);
        },
    );
    ev.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let soc_before = ev.soc;

    let (p_w, _q) = step_at(&mut ev, &env, 1.10, 60);

    approx_eq(p_w, 10_000.0);
    assert!(ev.soc > soc_before, "the pack accepts the charge");
    approx_eq(ev.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), -2.0);
}

/// The Volt-Watt ceiling follows its open-loop response time, settling
/// exactly after a long step and snapping in the instant mode.
#[test]
fn the_volt_watt_ceiling_lags_by_the_open_loop_response_time() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(None, Some(VoltWattSettings::default()), None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(-4_000.0)).unwrap();
    let alpha = -libm::expm1(-std::f64::consts::LN_10 / 10.0);
    let (first_p, _q) = step_at(&mut ev, &env, 1.10, 1);
    approx_eq(first_p, -(4_000.0_f64.min(5_000.0 * (1.0 - alpha))));
    let (settled_p, _q) = step_at(&mut ev, &env, 1.10, 900);
    approx_eq(settled_p, 0.0);

    let (mut instant, instant_env) = der_ev(
        true,
        false,
        Some(category_iii(None, Some(instant_volt_watt()), None)),
        |_| {},
    );
    instant.apply_control(&power_setpoint(-4_000.0)).unwrap();
    let (p_w, _q) = step_at(&mut instant, &instant_env, 1.10, 1);
    approx_eq(p_w, 0.0);
}

/// An online unity-PF step and an offline step both publish source zero.
/// A new external command must not carry that zero into an immediate
/// checkpoint after the command's authority has already changed.
#[test]
fn an_online_unity_pf_step_does_not_hide_a_new_external_source_on_immediate_restore() {
    let (mut source, env) = der_ev(true, false, None, |_| {});
    let (_p, _q) = step_at(&mut source, &env, 1.0, 60);
    assert_eq!(source.telemetry().get(tk::Q_SOURCE), Some(0.0));
    source
        .apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let checkpoint = source.save_state().expect("the immediate checkpoint saves");

    let (mut restored, _) = der_ev(true, false, None, |_| {});
    restored
        .load_state(&checkpoint)
        .expect("the live external authority restores");

    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(1.0));
}

/// The EV capability split: V2G runs both curves, V2L-only runs Volt-VAR
/// while utility-connected and rejects Volt-Watt at init and on live
/// update, and a unidirectional EV rejects `der_1547` at both boundaries.
#[test]
fn the_three_way_capability_contract_holds_at_init_and_update() {
    let (mut v2g, v2g_env) = der_ev(
        true,
        false,
        Some(category_iii(
            Some(instant_volt_var()),
            Some(instant_volt_watt()),
            None,
        )),
        |_| {},
    );
    v2g.apply_control(&power_setpoint(-4_000.0)).unwrap();
    let (p_w, q_var) = step_at(&mut v2g, &v2g_env, 1.08, 60);
    approx_eq(p_w, -2_500.0);
    approx_eq(q_var, 2_200.0);
    approx_eq(v2g.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);
    approx_eq(v2g.telemetry().get(tk::DER1547_VV_Q_PU).unwrap(), -0.44);
    approx_eq(v2g.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);

    let (mut v2l_only, v2l_env) = der_ev(
        false,
        true,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    v2l_only.apply_control(&power_setpoint(0.0)).unwrap();
    let (_p, q_var) = step_at(&mut v2l_only, &v2l_env, 1.08, 60);
    approx_eq(q_var, 2_200.0);
    let resolved: ResolvedDer1547 = v2l_only.resolved_der().expect("V2L-only DER");
    assert_eq!(resolved.technology, Der1547Technology::EnergyStorage);
    assert!(resolved.volt_var.is_some());
    assert!(resolved.volt_watt.is_none());

    let v2l_watt_error = ev_init_error(
        false,
        true,
        category_iii(None, Some(instant_volt_watt()), None),
    );
    assert!(
        v2l_watt_error.contains("volt_watt") && v2l_watt_error.contains("V2L-only"),
        "{v2l_watt_error}"
    );
    let before = v2l_only.save_state().expect("the state saves");
    let update_error = v2l_only
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
        })
        .expect_err("V2L-only rejects a volt_watt update");
    assert!(
        update_error.to_string().contains("V2L-only"),
        "{update_error}"
    );
    assert_eq!(v2l_only.save_state().expect("the state saves"), before);

    let unidirectional_error = ev_init_error(false, false, cat2_settings());
    assert!(
        unidirectional_error.contains("no export"),
        "{unidirectional_error}"
    );
    let (mut unidirectional, _) = der_ev(false, false, None, |_| {});
    let install_error = unidirectional
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(Some(cat2_settings())),
        })
        .expect_err("a unidirectional EV rejects a der_1547 update");
    assert!(
        install_error.to_string().contains("no export"),
        "{install_error}"
    );
    assert!(unidirectional.resolved_der().is_none());
}

/// A disabled export leg does not enlarge the active-power base of the
/// enabled leg's frequency response.
#[test]
fn v2l_only_frequency_watt_uses_the_enabled_export_rating() {
    let (mut ev, env) = der_ev(
        false,
        true,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let mut high_f = env;
    high_f.grid.frequency_hz = 61.0;

    let (p_w, _q) = step_at(&mut ev, &high_f, 1.0, 60);

    // The enabled V2L leg is rated 3,000 W; the disabled V2G leg's 5,000 W
    // setting must not dilute the droop. At 61 Hz the Generic response
    // removes the frequency beyond its deadband, scaled by the 0.05 slope.
    let delta_pu = (61.0 - 60.0 - IEEE1547_FW_DEADBAND_OF_HZ) / (60.0 * 0.05);
    let expected_w = 3_000.0 * (1.0 - delta_pu);
    approx_eq(p_w, -expected_w);
}

/// A live DER update replaces the apparent-power rating and profile
/// atomically, preserves pack, degradation, thermal, connection and
/// ready-by state, and rejects invalid or trip-disabling updates.
#[test]
fn a_live_der_update_is_atomic_and_preserves_pack_state() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |cfg| {
            cfg.initial_soc = Some(0.5);
        },
    );
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    ev.apply_control(&ControlSignal::EvSetReadyBy {
        departure_hour: 8.0,
        target_soc: 0.9,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    for _ in 0..3 {
        ev.step(&env, Duration::from_secs(60), &mut ports)
            .expect("the EV steps");
    }
    let soc = ev.soc;
    let temp = ev.battery_temp_c;
    let connection = ev.connection_state;
    let ready_by_hour = ev.ready_by_hour;
    let ready_by_soc = ev.ready_by_soc;
    let b1_accum = ev.degradation.b1_accum;
    let reversals = ev.rainflow.reversals.clone();

    let update = DerUpdate {
        inverter_capacity_va: Some(6_000.0),
        der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
    };
    assert!(ev.update_der(&update).expect("the update is valid"));
    assert_eq!(ev.charger_capacity_va, 6_000.0);
    assert_eq!(ev.inverter_capacity_va(), Some(6_000.0));
    let resolved = ev.resolved_der().expect("the layer stays configured");
    assert!(resolved.volt_var.is_none());
    assert!(resolved.volt_watt.is_some());
    assert_eq!(resolved.inverter_priority, InverterPriority::Watt);
    assert_eq!(ev.soc, soc);
    assert_eq!(ev.battery_temp_c, temp);
    assert_eq!(ev.connection_state, connection);
    assert_eq!(ev.ready_by_hour, ready_by_hour);
    assert_eq!(ev.ready_by_soc, ready_by_soc);
    assert_eq!(ev.degradation.b1_accum, b1_accum);
    assert_eq!(ev.rainflow.reversals, reversals);
    assert!(!ev.update_der(&update).expect("a repeated update is valid"));

    // Rejected updates leave the live state byte-identical.
    let before = ev.save_state().expect("the state saves");
    let empty = ev
        .update_der(&DerUpdate::default())
        .expect_err("an empty update is rejected");
    assert!(empty.to_string().contains("must change"), "{empty}");
    let under_rated = ev
        .update_der(&DerUpdate {
            inverter_capacity_va: Some(4_000.0),
            der_1547: None,
        })
        .expect_err("a VA rating below the active rating is rejected");
    assert!(
        under_rated.to_string().contains("inverter_capacity_va"),
        "{under_rated}"
    );
    let invalid_profile = ev
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(Some(Der1547Settings {
                category: None,
                grid_code: Some(crate::der1547::GridCode::En50549_1),
                overrides: None,
                volt_var: Some(instant_volt_var()),
                volt_watt: None,
                priority: None,
            })),
        })
        .expect_err("a profile that cannot resolve is rejected");
    assert!(
        invalid_profile.to_string().contains("en_50549_1"),
        "{invalid_profile}"
    );
    assert_eq!(ev.save_state().expect("the state saves"), before);

    // The installed profile and live rating govern the next step, and the
    // layer can be installed or removed live.
    let (mut unconfigured, unconfigured_env) = der_ev(true, false, None, |_| {});
    unconfigured
        .apply_control(&power_setpoint(-4_000.0))
        .unwrap();
    let (p_free, _q) = step_at(&mut unconfigured, &unconfigured_env, 1.08, 60);
    approx_eq(p_free, -4_000.0);
    assert!(unconfigured.resolved_der().is_none());
    unconfigured
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
        })
        .expect("the live install is valid");
    let (p_capped, _q) = step_at(&mut unconfigured, &unconfigured_env, 1.08, 60);
    approx_eq(p_capped, -2_500.0);
    unconfigured
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(None),
        })
        .expect("the live removal is valid");
    assert!(unconfigured.resolved_der().is_none());
    let (p_after, _q) = step_at(&mut unconfigured, &unconfigured_env, 1.08, 60);
    approx_eq(p_after, -4_000.0);
}

/// Removing the grid-code layer may return the charger to the legacy
/// active-power-priority regime, whose apparent rating may be below the
/// export rating just as it is at init and on checkpoint restore.
#[test]
fn removing_der_allows_a_legacy_active_power_priority_rating() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );

    ev.update_der(&DerUpdate {
        inverter_capacity_va: Some(4_000.0),
        der_1547: Some(None),
    })
    .expect("a layer removal may restore the legacy rating regime");

    assert!(ev.resolved_der().is_none());
    assert_eq!(ev.inverter_capacity_va(), Some(4_000.0));
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 5_000.0 })
        .unwrap();
    let (_p, q_var) = step_at(&mut ev, &env, 1.0, 60);
    approx_eq(q_var, 4_000.0);
    let state = ev.save_state().expect("the legacy state saves");
    let (mut restored, _) = der_ev(false, false, None, |cfg| {
        cfg.charger_capacity_va = Some(4_000.0);
    });
    restored
        .load_state(&state)
        .expect("the same legacy state restores");
    assert_eq!(restored.save_state().expect("the state saves"), state);
}

/// The trip latch blocks removing the grid-code layer holding it, and the
/// resolved read-back reports the runtime priority pin.
#[test]
fn a_live_update_cannot_remove_the_layer_while_tripped() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (_p, _q) = step_at(&mut ev, &env, 0.6, 900);
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    let err = ev
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(None),
        })
        .expect_err("a tripped layer cannot be removed live");
    assert!(err.to_string().contains("tripped"), "{err}");
    assert!(ev.resolved_der().is_some());

    let (mut pinned, _) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    assert_eq!(
        pinned.resolved_der().expect("configured").inverter_priority,
        InverterPriority::Var
    );
    pinned
        .apply_control(&ControlSignal::InverterPriorityMode {
            priority: InverterPriority::Cpf,
        })
        .unwrap();
    assert_eq!(
        pinned.resolved_der().expect("configured").inverter_priority,
        InverterPriority::Cpf
    );
}

/// A checkpoint restores the live rating, priority pin, reactive authority
/// and controller state; a v10 blob is refused rather than migrated.
#[test]
fn a_checkpoint_restores_the_live_der_state_and_refuses_prior_versions() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(VoltVarSettings::default()), None, None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    ev.apply_control(&ControlSignal::InverterPriorityMode {
        priority: InverterPriority::Cpf,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 2_500.0 })
        .unwrap();
    step_at(&mut ev, &env, 1.05, 60);
    let state = ev.save_state().expect("the state saves");
    assert_eq!(Ev::checkpoint_version(), 12);

    for prior in [10u32, 11u32] {
        let mut stale = state.clone();
        stale[..4].copy_from_slice(&prior.to_le_bytes());
        let err = ev
            .load_state(&stale)
            .expect_err("a prior-version blob is refused, not migrated");
        assert!(err.to_string().contains(&format!("blob={prior}")), "{err}");
    }

    let (mut restored, _) = der_ev(
        true,
        false,
        Some(category_iii(Some(VoltVarSettings::default()), None, None)),
        |_| {},
    );
    restored.load_state(&state).expect("the state restores");
    assert_eq!(restored.inverter_capacity_va(), Some(5_000.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);
    let (_p, q_var) = step_at(&mut restored, &env, 1.05, 60);
    approx_eq(q_var, 2_500.0);
    approx_eq(restored.telemetry().get(tk::Q_SOURCE).unwrap(), 1.0);
}

/// Restoring over equipment that already ran must publish the checkpoint's
/// controller state, not the target's previous step outcome.
#[test]
fn a_checkpoint_replaces_the_previous_step_outcome() {
    let settings = category_iii(Some(instant_volt_var()), None, None);
    let (mut source, env) = der_ev(true, false, Some(settings.clone()), |_| {});
    step_at(&mut source, &env, 1.0, 60);
    let state = source.save_state().expect("the online state saves");

    let (mut restored, _) = der_ev(true, false, Some(settings), |_| {});
    step_at(&mut restored, &env, 0.6, 900);
    assert_eq!(restored.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    restored.load_state(&state).expect("the online state loads");
    assert_eq!(restored.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
}

/// The reactive source and flow are published state: an off-home checkpoint
/// must not restore as though Volt-VAR were still online or delivering vars.
#[test]
fn a_checkpoint_restores_the_offline_reactive_source() {
    let settings = category_iii(Some(instant_volt_var()), None, None);
    for connection in [
        EvConnectionState::Disconnected,
        EvConnectionState::AwayPluggedIn,
    ] {
        let (mut source, env) = der_ev(true, false, Some(settings.clone()), |cfg| {
            cfg.heater_power_w = Some(1_500.0);
            cfg.battery_temp_c = Some(0.0);
        });
        source.apply_control(&power_setpoint(2_000.0)).unwrap();
        let (p_w, q_var) = step_at(&mut source, &env, 1.08, 60);
        assert!(p_w > 0.0 && q_var > 0.0);
        assert!(source.telemetry().get(tk::HEATER_POWER_W).unwrap() > 0.0);
        assert_eq!(source.telemetry().get(tk::Q_SOURCE), Some(4.0));
        if connection == EvConnectionState::AwayPluggedIn {
            source
                .apply_control(&ControlSignal::EvPlugIn {
                    state: EvConnectionState::Disconnected,
                })
                .unwrap();
        }
        source
            .apply_control(&ControlSignal::EvPlugIn { state: connection })
            .unwrap();
        assert_eq!(
            source.update_control(&env),
            source.core_output().state.operating_mode.unwrap(),
            "a between-step control does not rewrite the last published step outcome"
        );
        let state = source.save_state().expect("the offline state saves");

        let (mut restored, _) = der_ev(true, false, Some(settings.clone()), |_| {});
        step_at(&mut restored, &env, 1.08, 60);
        assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(4.0));

        restored
            .load_state(&state)
            .expect("the offline state loads");
        assert_eq!(
            (
                restored.telemetry().get(tk::ACTIVE_POWER_KW),
                restored.telemetry().get(tk::Q_SOURCE),
                restored.telemetry().get(tk::REACTIVE_POWER_KVAR),
                restored.telemetry().get(tk::HEATER_POWER_W),
                restored.core_output().flows.reactive_power_var,
                restored.core_output().state.operating_mode,
            ),
            (
                Some(0.0),
                Some(0.0),
                Some(0.0),
                Some(0.0),
                Some(0.0),
                Some(OperatingMode::Off),
            ),
            "{connection:?} must restore with no residential delivery or active mode"
        );
        assert_eq!(restored.save_state().expect("the state saves"), state);
    }
}

/// A home plug-in between steps refreshes the offline zero back to the live
/// authority, so an immediate checkpoint restores the online source.
#[test]
fn a_reconnect_refreshes_the_immediate_checkpoint_reactive_source() {
    let settings = category_iii(Some(instant_volt_var()), None, None);
    let (mut ev, env) = der_ev(true, false, Some(settings.clone()), |_| {});
    step_at(&mut ev, &env, 1.08, 60);
    assert_eq!(ev.telemetry().get(tk::Q_SOURCE), Some(4.0));
    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    let offline = ev.save_state().expect("the offline state saves");
    let (mut restored, _) = der_ev(true, false, Some(settings), |_| {});
    restored
        .load_state(&offline)
        .expect("the offline state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(0.0));

    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::HomePluggedIn,
    })
    .unwrap();
    let reconnected = ev.save_state().expect("the reconnected state saves");
    restored
        .load_state(&reconnected)
        .expect("the reconnected state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(4.0));
}

/// Reactive authority changes between steps refresh the persisted source,
/// so an immediate checkpoint always restores under the new authority.
#[test]
fn reactive_authority_changes_keep_immediate_checkpoints_restorable() {
    let settings = category_iii(Some(instant_volt_var()), None, None);
    let (mut ev, env) = der_ev(true, false, Some(settings.clone()), |_| {});
    step_at(&mut ev, &env, 1.08, 60);
    let (mut restored, _) = der_ev(true, false, Some(settings), |_| {});

    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let state = ev.save_state().expect("the external-Q state saves");
    restored
        .load_state(&state)
        .expect("the external-Q state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(1.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);

    ev.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();
    let state = ev.save_state().expect("the power-factor state saves");
    restored
        .load_state(&state)
        .expect("the power-factor state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(2.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);

    ev.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let state = ev.save_state().expect("the released state saves");
    restored
        .load_state(&state)
        .expect("the released state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(4.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);
}

/// A checkpoint taken after a live rating and profile reconfiguration
/// restores that live configuration, and a layer removal rides it too.
#[test]
fn a_checkpoint_restores_a_live_reconfiguration() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    ev.update_der(&DerUpdate {
        inverter_capacity_va: Some(6_000.0),
        der_1547: Some(Some(category_iii(
            Some(VoltVarSettings {
                q4_pu: Some(-0.30),
                open_loop_response_time_s: Some(0.0),
                ..Default::default()
            }),
            None,
            None,
        ))),
    })
    .expect("the update is valid");
    let state = ev.save_state().expect("the state saves");

    let (mut restored, _) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    restored.load_state(&state).expect("the state restores");
    assert_eq!(restored.inverter_capacity_va(), Some(6_000.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);
    let (_p, q_var) = step_at(&mut restored, &env, 1.08, 60);
    approx_eq(q_var, 1_800.0);

    ev.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(None),
    })
    .expect("the removal is valid");
    let removed = ev.save_state().expect("the state saves");
    restored.load_state(&removed).expect("the state restores");
    assert!(restored.resolved_der().is_none());
}

/// A live profile change updates the published reactive source to match
/// the new controller, so a checkpoint taken immediately after the update
/// restores into the updated profile.
#[test]
fn a_live_profile_change_keeps_the_checkpoint_reactive_source_consistent() {
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    step_at(&mut ev, &env, 1.08, 60);
    assert_eq!(ev.telemetry().get(tk::Q_SOURCE), Some(4.0));

    ev.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
    })
    .expect("the profile replacement is valid");
    let state = ev.save_state().expect("the state saves");

    let (mut restored, env) = der_ev(
        true,
        false,
        Some(category_iii(None, Some(instant_volt_watt()), None)),
        |_| {},
    );
    restored
        .load_state(&state)
        .expect("the post-update checkpoint restores");
    assert_eq!(
        restored.telemetry().get(tk::Q_SOURCE),
        Some(0.0),
        "the removed Volt-VAR curve leaves no stale volt-var source"
    );
    let (_p, q_var) = step_at(&mut restored, &env, 1.0, 60);
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(0.0));
    assert!(q_var.abs() < 1e-9);
}

/// A checkpoint whose own ratings or export capability cannot support its
/// grid-code layer is refused before mutating.
#[test]
fn a_checkpoint_the_ev_cannot_run_is_refused_before_mutating() {
    let (source, env) = der_ev(
        true,
        false,
        Some(category_iii(
            Some(instant_volt_var()),
            Some(instant_volt_watt()),
            None,
        )),
        |_| {},
    );
    let state = source.save_state().expect("the state saves");

    // Crafted checkpoint with charger_capacity_va below its own enabled export rating.
    let mut under_va: super::super::EvCheckpoint = crate::load_versioned(
        &state,
        Ev::checkpoint_version(),
        "Ev",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    under_va.charger_capacity_va = 4_000.0;
    let under_va_blob = crate::try_save_versioned(&under_va, Ev::checkpoint_version(), "Ev")
        .expect("the malformed fixture serializes");

    let (mut restored, _) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |cfg| {
            cfg.v2g_max_discharge_w = Some(6_000.0);
            cfg.charger_capacity_va = Some(6_000.0);
        },
    );
    let before = restored.save_state().expect("the state saves");
    let err = restored
        .load_state(&under_va_blob)
        .expect_err("a checkpoint whose VA rating is below its export rating is refused");
    assert!(err.to_string().contains("charger_capacity_va"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
    restored.apply_control(&power_setpoint(0.0)).unwrap();
    let (_p, q) = step_at(&mut restored, &env, 1.0, 60);
    approx_eq(q, 0.0);

    // Crafted checkpoint with V2L-only capability carrying a Volt-Watt curve.
    let mut v2l_with_vw: super::super::EvCheckpoint = crate::load_versioned(
        &state,
        Ev::checkpoint_version(),
        "Ev",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    v2l_with_vw.v2g_enabled = false;
    v2l_with_vw.v2l_enabled = true;
    v2l_with_vw.v2l_max_discharge_w = 5_000.0;
    let v2l_blob = crate::try_save_versioned(&v2l_with_vw, Ev::checkpoint_version(), "Ev")
        .expect("the malformed fixture serializes");

    let before = restored.save_state().expect("the state saves");
    let err = restored
        .load_state(&v2l_blob)
        .expect_err("a V2L-only checkpoint carrying Volt-Watt is refused");
    assert!(err.to_string().contains("volt_watt"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
}

/// Restoring an EV checkpoint reconciles `der_active_rating_w` with the
/// restored export legs so subsequent `update_der` validation and droop
/// scaling always agree with the restored capability.
#[test]
fn restored_ev_reconciles_its_der_active_rating_with_the_restored_legs() {
    // Source EV: 6 kW V2L leg, no grid-code layer.
    let (source, _) = der_ev(false, true, None, |cfg| {
        cfg.max_charging_power_w = 6_000.0;
        cfg.v2l_max_discharge_w = Some(6_000.0);
        cfg.charger_capacity_va = Some(6_000.0);
    });
    let state = source.save_state().expect("the source state saves");

    // Destination EV: 3 kW V2L leg. Loading the 6 kW checkpoint restores the
    // 6 kW export leg and must re-derive `der_active_rating_w` to 6 kW.
    let (mut restored, _) = der_ev(false, true, None, |cfg| {
        cfg.max_charging_power_w = 6_000.0;
        cfg.v2l_max_discharge_w = Some(3_000.0);
        cfg.charger_capacity_va = Some(6_000.0);
    });
    restored
        .load_state(&state)
        .expect("the 6 kW no-layer checkpoint restores");
    assert_eq!(restored.save_state().expect("re-saves"), state);

    // A 4 kVA apparent rating is below the restored 6 kW export leg and must
    // be refused when installing a grid-code layer.
    let err = restored
        .update_der(&DerUpdate {
            inverter_capacity_va: Some(4_000.0),
            der_1547: Some(Some(category_iii(Some(instant_volt_var()), None, None))),
        })
        .expect_err("a 4 kVA rating must be refused below the restored 6 kW export leg");
    assert!(err.to_string().contains("6000"), "{err}");

    // Installing at 6 kVA succeeds and saves a checkpoint a fresh 6 kW EV loads.
    restored
        .update_der(&DerUpdate {
            inverter_capacity_va: Some(6_000.0),
            der_1547: Some(Some(category_iii(Some(instant_volt_var()), None, None))),
        })
        .expect("a 6 kVA update matches the restored 6 kW leg");
    let after_update = restored.save_state().expect("post-update state saves");
    let (mut fresh_6kw, _) = der_ev(false, true, None, |cfg| {
        cfg.max_charging_power_w = 6_000.0;
        cfg.v2l_max_discharge_w = Some(6_000.0);
        cfg.charger_capacity_va = Some(6_000.0);
    });
    fresh_6kw
        .load_state(&after_update)
        .expect("a fresh 6 kW EV restores the post-update checkpoint");
    assert_eq!(fresh_6kw.save_state().expect("re-saves"), after_update);
}

/// With `q_at_night = false`, Volt-Watt curtailing an active EV V2G export to
/// zero at `1.10 pu` must still deliver Volt-VAR absorption, while a genuinely
/// idle EV delivers zero vars.
#[test]
fn volt_var_with_q_at_night_false_absorbs_when_volt_watt_curtails_to_zero() {
    let vv = VoltVarSettings {
        q_at_night: Some(false),
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    };
    let vw = instant_volt_watt();
    let (mut ev, env) = der_ev(
        true,
        false,
        Some(category_iii(Some(vv), Some(vw), None)),
        |_| {},
    );

    ev.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (p_110, q_110) = step_at(&mut ev, &env, 1.10, 60);
    approx_eq(p_110, 0.0);
    approx_eq(q_110, 2_200.0);

    // Genuinely idle EV with q_at_night = false delivers 0 var.
    ev.apply_control(&power_setpoint(0.0)).unwrap();
    let (p_idle, q_idle) = step_at(&mut ev, &env, 1.10, 60);
    approx_eq(p_idle, 0.0);
    approx_eq(q_idle, 0.0);
}

/// A non-finite external setpoint or a poisoned controller filter in the
/// checkpoint is rejected before mutation.
#[test]
fn a_checkpoint_rejects_a_nonfinite_setpoint_or_filter_before_mutating() {
    let (source, _) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    let state = source.save_state().expect("the valid state saves");

    let mut decoded: super::super::EvCheckpoint = crate::load_versioned(
        &state,
        Ev::checkpoint_version(),
        "Ev",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    decoded.reactive_mode = ReactiveControlMode::ExternalQ;
    decoded.q_setpoint_var = Some(f64::NAN);
    decoded.q_setpoint_source = 1;
    let malformed = crate::try_save_versioned(&decoded, Ev::checkpoint_version(), "Ev")
        .expect("the malformed fixture serializes");
    let (mut restored, _) = der_ev(
        true,
        false,
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |_| {},
    );
    restored
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1_234.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    let before = restored.save_state().expect("the state saves");
    let err = restored
        .load_state(&malformed)
        .expect_err("a non-finite external setpoint is rejected");
    assert!(err.to_string().contains("q_setpoint_var"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);

    let mut decoded: super::super::EvCheckpoint = crate::load_versioned(
        &state,
        Ev::checkpoint_version(),
        "Ev",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    if let Some(snapshot) = decoded.der1547.as_mut() {
        snapshot.voltage.vv_q_lpf_var = f64::NAN;
    }
    let malformed = crate::try_save_versioned(&decoded, Ev::checkpoint_version(), "Ev")
        .expect("the malformed fixture serializes");
    let err = restored
        .load_state(&malformed)
        .expect_err("a non-finite filter state is rejected");
    assert!(err.to_string().contains("volt-var"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
}

/// The checkpoint's reactive mode, optional setpoint, and source are one
/// authority state: accepting a stale external setpoint in Automatic mode
/// would let the legacy calculation deliver it while telemetry names a
/// different source.
#[test]
fn a_checkpoint_rejects_an_inconsistent_reactive_authority_before_mutating() {
    let (source, _) = der_ev(false, false, None, |_| {});
    let state = source.save_state().expect("the valid state saves");
    let mut decoded: super::super::EvCheckpoint = crate::load_versioned(
        &state,
        Ev::checkpoint_version(),
        "Ev",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    decoded.reactive_mode = ReactiveControlMode::Automatic;
    decoded.q_setpoint_var = Some(1_000.0);
    decoded.q_setpoint_source = 1;
    let malformed = crate::try_save_versioned(&decoded, Ev::checkpoint_version(), "Ev")
        .expect("the malformed fixture serializes");

    let (mut restored, _) = der_ev(false, false, None, |_| {});
    restored
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1_234.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    let before = restored.save_state().expect("the state saves");

    let err = restored
        .load_state(&malformed)
        .expect_err("an Automatic mode with an external setpoint is rejected");
    assert!(err.to_string().contains("reactive authority"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);

    let mut decoded: super::super::EvCheckpoint = crate::load_versioned(
        &state,
        Ev::checkpoint_version(),
        "Ev",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    decoded.reactive_mode = ReactiveControlMode::ExternalQ;
    decoded.q_setpoint_var = Some(1_000.0);
    decoded.q_setpoint_source = 1;
    decoded.q_source = 4.0;
    let malformed = crate::try_save_versioned(&decoded, Ev::checkpoint_version(), "Ev")
        .expect("the malformed fixture serializes");
    let err = restored
        .load_state(&malformed)
        .expect_err("a source that disagrees with the reactive mode is rejected");
    assert!(err.to_string().contains("reactive source"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
}

/// The internal voltage-response channels are declared on every EV and
/// report zero without a configured curve.
#[test]
fn the_voltage_response_channels_are_declared_on_every_ev() {
    let (mut ev, env) = der_ev(false, false, None, |_| {});
    step_at(&mut ev, &env, 1.0, 60);
    let names: Vec<&str> = ev
        .descriptor()
        .telemetry_fields
        .iter()
        .map(|field| field.name.as_ref())
        .collect();
    for channel in [tk::DER1547_VV_Q_PU, tk::DER1547_VW_LIMIT_PU, tk::Q_SOURCE] {
        assert!(names.contains(&channel), "{channel} is declared");
        assert_eq!(ev.telemetry().get(channel), Some(0.0), "{channel} is 0");
    }
}

/// A legacy EV without a grid-code layer keeps its active-power-priority
/// apparent rating across a checkpoint round trip, even when that rating is
/// below the export rating.
#[test]
fn a_legacy_checkpoint_with_active_power_priority_restores() {
    let (mut ev, _) = der_ev(false, false, None, |cfg| {
        cfg.max_charging_power_w = 7_200.0;
        cfg.charger_capacity_va = Some(4_000.0);
    });
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 5_000.0 })
        .unwrap();
    let state = ev.save_state().expect("the state saves");
    assert_eq!(ev.inverter_capacity_va(), Some(4_000.0));

    let (mut restored, env) = der_ev(false, false, None, |cfg| {
        cfg.max_charging_power_w = 7_200.0;
        cfg.charger_capacity_va = Some(4_000.0);
    });
    restored
        .load_state(&state)
        .expect("the legacy state restores");
    assert_eq!(restored.inverter_capacity_va(), Some(4_000.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);
    let (p_w, q_var) = step_at(&mut restored, &env, 1.0, 60);
    assert!(p_w > 0.0, "the legacy active-power priority keeps charging");
    assert!(
        q_var.abs() <= 4_000.0 + 1e-6,
        "the reactive clamp uses the live apparent rating: {q_var}"
    );
}
