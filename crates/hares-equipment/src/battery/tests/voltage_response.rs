//! Behavioural tests for the battery autonomous voltage response, reactive
//! arbitration, live DER reconfiguration, and checkpointed DER state.

use std::time::Duration;

use hares_types::{
    ControlSignal, EnvironmentState, InverterPriority, PortSlots, telemetry_keys as tk,
};

use super::super::{Battery, BatteryConfig};
use super::*;
use crate::der1547::{Der1547Category, Der1547Settings};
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

fn ac_battery(
    der_1547: Option<Der1547Settings>,
    configure: impl FnOnce(&mut BatteryConfig),
) -> (Battery, EnvironmentState) {
    let mut cfg = battery_config_fields();
    cfg.standby_power_w = Some(0.0);
    cfg.self_discharge_pct_per_day = Some(0.0);
    cfg.initial_cell_temp_c = Some(25.0);
    cfg.inverter_efficiency = Some(1.0);
    cfg.charge_efficiency = Some(1.0);
    cfg.discharge_efficiency = Some(1.0);
    cfg.inverter_capacity_va = Some(5_000.0);
    cfg.der_1547 = der_1547;
    configure(&mut cfg);
    let config = EquipmentConfig::from_typed("Test Battery".into(), "Battery".into(), cfg).unwrap();
    let env = base_env();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).unwrap();
    (bat, env)
}

fn ac_voltage_battery(
    volt_var: Option<VoltVarSettings>,
    volt_watt: Option<VoltWattSettings>,
    priority: Option<InverterPriority>,
) -> (Battery, EnvironmentState) {
    ac_battery(Some(category_iii(volt_var, volt_watt, priority)), |_| {})
}

fn step_at(bat: &mut Battery, env: &EnvironmentState, v_pu: f64, dt_s: u64) -> (f64, f64) {
    let mut stepped = env.clone();
    stepped.grid.voltage_pu = v_pu;
    let mut ports = PortSlots::default();
    bat.step(&stepped, Duration::from_secs(dt_s), &mut ports)
        .expect("the battery steps");
    (
        ports.electrical.net_active_w(),
        ports.electrical.reactive_power_var,
    )
}

fn approx_eq(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "expected {expected}, got {actual}"
    );
}

fn power_setpoint(active_power_w: f64) -> ControlSignal {
    ControlSignal::PowerSetpoint {
        active_power_w,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    }
}

/// A tripped battery delivers zero reactive power while the energized bus
/// keeps its 10 W auxiliary standby supply.
#[test]
fn a_tripped_battery_delivers_zero_vars_and_keeps_live_bus_standby() {
    let (mut bat, env) = ac_battery(Some(cat2_settings()), |cfg| {
        cfg.standby_power_w = Some(10.0);
    });
    bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let (_p, q) = step_at(&mut bat, &env, 1.0, 900);
    approx_eq(q, 1_000.0);

    let (p, q) = step_at(&mut bat, &env, 0.6, 900);
    assert_eq!(
        bat.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the sustained sag trips the configured inverter"
    );
    approx_eq(p, 10.0);
    approx_eq(q, 0.0);
    approx_eq(bat.telemetry().get("reactive_power_kvar").unwrap(), 0.0);
}

/// The storage Volt-VAR curve governs the reactive output across the
/// standard's voltage band, including 24/7 idle STATCOM support at zero
/// active power, and reports the request in IEEE per unit.
#[test]
fn the_volt_var_curve_governs_storage_reactive_output_across_the_band() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    for (v_pu, expected_injection_pu) in [
        (0.92, 0.44),
        (0.95, 0.22),
        (1.0, 0.0),
        (1.05, -0.22),
        (1.08, -0.44),
    ] {
        let (p_w, q_var) = step_at(&mut bat, &env, v_pu, 60);
        approx_eq(p_w, 0.0);
        approx_eq(q_var, -expected_injection_pu * 5_000.0);
        approx_eq(
            bat.telemetry().get(tk::DER1547_VV_Q_PU).unwrap(),
            expected_injection_pu,
        );
        approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
    }
}

/// The open-loop response time shapes the autonomous request, an exact QSTS
/// response time applies its curve in the same step, and a long step settles
/// on the curve exactly.
#[test]
fn the_volt_var_response_lags_by_the_open_loop_response_time() {
    let (mut bat, env) = ac_voltage_battery(Some(VoltVarSettings::default()), None, None);
    let alpha = -libm::expm1(-std::f64::consts::LN_10 / 5.0);
    let (_p, first_q) = step_at(&mut bat, &env, 1.08, 1);
    approx_eq(first_q, alpha * 2_200.0);
    let (_p, settled_q) = step_at(&mut bat, &env, 1.08, 900);
    approx_eq(settled_q, 2_200.0);

    let (mut instant, instant_env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    let (_p, q_var) = step_at(&mut instant, &instant_env, 1.08, 1);
    approx_eq(q_var, 2_200.0);
}

/// A release returns reactive control to the Volt-VAR curve from the reactive
/// power the inverter last delivered, ramping through the open-loop response
/// time instead of jumping.
#[test]
fn a_release_returns_to_the_curve_from_the_delivered_reactive_power() {
    let (mut bat, env) = ac_voltage_battery(Some(VoltVarSettings::default()), None, None);
    step_at(&mut bat, &env, 1.0, 60);
    bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 3_000.0 })
        .unwrap();
    let (_p, delivered_q) = step_at(&mut bat, &env, 1.0, 60);
    approx_eq(delivered_q, 3_000.0);
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 1.0);

    bat.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (_p, transferred_q) = step_at(&mut bat, &env, 1.08, 1);
    let alpha = -libm::expm1(-std::f64::consts::LN_10 / 5.0);
    let target_q = 0.44 * 5_000.0;
    approx_eq(
        transferred_q,
        delivered_q + alpha * (target_q - delivered_q),
    );
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
}

/// Volt-Watt stays in force under an explicit power factor, and releasing the
/// power factor transfers into Volt-VAR from the delivered vars.
#[test]
fn a_power_factor_release_preserves_volt_watt_and_ramps_into_volt_var() {
    let (mut bat, env) = ac_voltage_battery(
        Some(VoltVarSettings::default()),
        Some(instant_volt_watt()),
        None,
    );
    step_at(&mut bat, &env, 1.0, 60);
    bat.apply_control(&power_setpoint(2_000.0)).unwrap();
    bat.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();
    let (p_w, delivered_q) = step_at(&mut bat, &env, 1.08, 60);
    approx_eq(p_w, 2_000.0);
    approx_eq(delivered_q, 2_000.0 * 0.8_f64.acos().tan());
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);
    approx_eq(bat.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);

    bat.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (p_after_w, transferred_q) = step_at(&mut bat, &env, 1.08, 1);
    let alpha = -libm::expm1(-std::f64::consts::LN_10 / 5.0);
    let target_q = 2_200.0;
    approx_eq(p_after_w, 2_000.0);
    approx_eq(
        transferred_q,
        delivered_q + alpha * (target_q - delivered_q),
    );
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
    approx_eq(bat.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);
}

/// Signed storage Volt-Watt: at the default `p2_pu = 0.0` an existing charge
/// is preserved while export is capped at zero; a custom negative `p2_pu`
/// requests active charging, bounded by the charge rating and SOC headroom.
#[test]
fn signed_storage_volt_watt_preserves_charging_and_caps_export() {
    let (mut bat, env) = ac_voltage_battery(None, Some(instant_volt_watt()), None);
    bat.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (p_charge, _q) = step_at(&mut bat, &env, 1.10, 60);
    approx_eq(p_charge, 2_000.0);
    approx_eq(bat.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.0);

    bat.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (p_discharge, _q) = step_at(&mut bat, &env, 1.10, 60);
    approx_eq(p_discharge, 0.0);
    approx_eq(bat.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.0);
}

#[test]
fn a_negative_p2_volt_watt_requests_charging_within_the_charge_rating() {
    let charging_watt = VoltWattSettings {
        p2_pu: Some(-1.0),
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    };
    let (mut bat, env) = ac_voltage_battery(None, Some(charging_watt.clone()), None);
    bat.max_charge_w = 2_000.0;
    let soc_before = bat.soc;
    let (p_w, _q) = step_at(&mut bat, &env, 1.10, 60);
    approx_eq(p_w, 2_000.0);
    assert!(bat.soc > soc_before, "the pack charges from the request");
    // The negative ceiling scales by the 2 kW charge rating, reported per
    // unit of the 5 kW active-power rating.
    approx_eq(bat.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), -0.4);

    let (mut full, full_env) = ac_voltage_battery(None, Some(charging_watt), None);
    full.max_charge_w = 5_000.0;
    full.soc = full.max_soc - 0.001;
    let soc_before = full.soc;
    let (p_w, _q) = step_at(&mut full, &full_env, 1.10, 3_600);
    assert!(p_w > 0.0, "the pack accepts what its headroom allows");
    assert!(p_w < 5_000.0, "SOC headroom bounds the charge: {p_w} W");
    assert!(full.soc <= full.max_soc + 1e-12);
    assert!(full.soc > soc_before);
}

/// An online unity-PF step publishes source zero just as an offline step
/// does. An external command before an immediate checkpoint must still
/// restore its own source rather than inheriting that ambiguous zero.
#[test]
fn an_online_unity_pf_step_does_not_hide_a_new_external_source_on_immediate_restore() {
    let (mut source, env) = ac_battery(None, |_| {});
    let (_p, _q) = step_at(&mut source, &env, 1.0, 60);
    assert_eq!(source.telemetry().get(tk::Q_SOURCE), Some(0.0));
    source
        .apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let checkpoint = source.save_state().expect("the immediate checkpoint saves");

    let (mut restored, _) = ac_battery(None, |_| {});
    restored
        .load_state(&checkpoint)
        .expect("the live external authority restores");

    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(1.0));
}

/// The pre-commit VA circle honours the inverter priority across Watt, Var,
/// and Cpf before energy commits, with the default following the configured
/// Volt-VAR curve.
#[test]
fn precommit_circle_enforces_each_inverter_priority() {
    let overload = |priority_signal: Option<InverterPriority>,
                    settings_priority: Option<InverterPriority>| {
        let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, settings_priority);
        if let Some(priority) = priority_signal {
            bat.apply_control(&ControlSignal::InverterPriorityMode { priority })
                .unwrap();
        }
        bat.apply_control(&power_setpoint(-4_000.0)).unwrap();
        bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 4_000.0 })
            .unwrap();
        step_at(&mut bat, &env, 1.0, 60)
    };

    // The default priority is Var when a Volt-VAR curve is configured: Q is
    // held and active power yields to the circle.
    let (p_w, q_var) = overload(None, None);
    approx_eq(p_w, -3_000.0);
    approx_eq(q_var, 4_000.0);

    // An explicit profile priority wins over the Volt-VAR default.
    let (p_w, q_var) = overload(None, Some(InverterPriority::Watt));
    approx_eq(p_w, -4_000.0);
    approx_eq(q_var, 3_000.0);

    // A runtime priority pin wins over the profile default.
    let (p_w, q_var) = overload(Some(InverterPriority::Watt), None);
    approx_eq(p_w, -4_000.0);
    approx_eq(q_var, 3_000.0);

    // Cpf scales the overloaded pair to the apparent-power rating.
    let (p_w, q_var) = overload(Some(InverterPriority::Cpf), None);
    let corner = 5_000.0 / 2.0_f64.sqrt();
    approx_eq(p_w, -corner);
    approx_eq(q_var, corner);
    assert!((p_w * p_w + q_var * q_var - 25_000_000.0).abs() < 1e-3);
}

/// Constant-power-factor limiting scales the reactive component of an
/// overloaded request even when the pack's SOC headroom then reduces the
/// active power it can deliver.
#[test]
fn cpf_limiting_preserves_the_scaled_vars_when_soc_limits_active_delivery() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    bat.apply_control(&ControlSignal::InverterPriorityMode {
        priority: InverterPriority::Cpf,
    })
    .unwrap();
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -5_000.0,
        reactive_power_var: Some(3_000.0),
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    bat.soc = bat.min_soc + 0.001;

    let (p_w, q_var) = step_at(&mut bat, &env, 1.0, 3_600);
    assert!(
        p_w < 0.0 && p_w > -5_000.0,
        "the fixture must exercise the SOC delivery clamp: {p_w} W"
    );
    let scale = 5_000.0 / (5_000.0_f64 * 5_000.0 + 3_000.0 * 3_000.0).sqrt();
    approx_eq(q_var, 3_000.0 * scale);
}

/// The internal voltage-response channels are declared on every battery and
/// report zero without a configured curve.
#[test]
fn the_voltage_response_channels_are_declared_on_every_battery() {
    let (mut bat, env) = ac_battery(None, |_| {});
    step_at(&mut bat, &env, 1.0, 60);
    let names: Vec<&str> = bat
        .descriptor()
        .telemetry_fields
        .iter()
        .map(|field| field.name.as_ref())
        .collect();
    for channel in [tk::DER1547_VV_Q_PU, tk::DER1547_VW_LIMIT_PU, tk::Q_SOURCE] {
        assert!(names.contains(&channel), "{channel} is declared");
        assert_eq!(bat.telemetry().get(channel), Some(0.0), "{channel} is 0");
    }
}

// -- Live DER reconfiguration. --

/// A live update replaces the apparent-power rating and profile atomically,
/// and leaves the pack state untouched.
#[test]
fn a_live_der_update_replaces_the_rating_and_profile() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    step_at(&mut bat, &env, 1.08, 60);
    let soc = bat.soc;
    let update = DerUpdate {
        inverter_capacity_va: Some(6_000.0),
        der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
    };
    assert!(bat.update_der(&update).expect("the update is valid"));
    assert_eq!(bat.inverter_capacity_va(), Some(6_000.0));
    let resolved = bat.resolved_der().expect("the layer stays configured");
    assert!(resolved.volt_var.is_none());
    assert!(resolved.volt_watt.is_some());
    assert_eq!(bat.soc, soc);
    assert!(!bat.update_der(&update).expect("a repeated update is valid"));

    let (p_w, q_var) = step_at(&mut bat, &env, 1.08, 60);
    approx_eq(p_w, 0.0);
    assert!(
        q_var.abs() < 1e-9,
        "the removed curve holds no vars: {q_var}"
    );
}

/// A rejected live update leaves the inverter and pack state exactly as they
/// were.
#[test]
fn a_rejected_der_update_leaves_the_battery_untouched() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 1_200.0 })
        .unwrap();
    step_at(&mut bat, &env, 1.0, 60);
    let before = bat.save_state().expect("the state saves");

    let empty = bat
        .update_der(&DerUpdate::default())
        .expect_err("an empty update is rejected");
    assert!(empty.to_string().contains("must change"), "{empty}");

    let under_rated = bat
        .update_der(&DerUpdate {
            inverter_capacity_va: Some(4_000.0),
            der_1547: None,
        })
        .expect_err("a VA rating below the active rating is rejected");
    assert!(
        under_rated.to_string().contains("inverter_capacity_va"),
        "{under_rated}"
    );

    let invalid_profile = bat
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

    assert_eq!(bat.save_state().expect("the state saves"), before);
    assert_eq!(bat.inverter_capacity_va(), Some(5_000.0));
}

/// A live update installs the grid-code layer where none was configured and
/// removes it again, with the new controller driving the next step.
#[test]
fn a_live_der_update_installs_and_removes_the_grid_code_layer() {
    let (mut bat, env) = ac_battery(None, |_| {});
    bat.apply_control(&power_setpoint(-4_000.0)).unwrap();
    let (p_free, _q) = step_at(&mut bat, &env, 1.08, 60);
    approx_eq(p_free, -4_000.0);
    assert!(bat.resolved_der().is_none());

    bat.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
    })
    .expect("the live install is valid");
    assert!(bat.resolved_der().is_some());
    let (p_capped, _q) = step_at(&mut bat, &env, 1.08, 60);
    approx_eq(p_capped, -2_500.0);
    approx_eq(bat.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);

    bat.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(None),
    })
    .expect("the live removal is valid");
    assert!(bat.resolved_der().is_none());
    let (p_after, _q) = step_at(&mut bat, &env, 1.08, 60);
    approx_eq(p_after, -4_000.0);
}

/// Recovery while the grid-code layer is installed rearms the unconfigured
/// watcher's edge detection before a later removal.
#[test]
fn live_install_and_remove_does_not_hide_a_later_unconfigured_excursion() {
    let (mut bat, env) = ac_battery(None, |_| {});
    step_at(&mut bat, &env, 0.6, 1);
    assert_eq!(
        bat.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
        Some(1.0)
    );

    bat.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(Some(cat2_settings())),
    })
    .expect("the live install is valid");
    step_at(&mut bat, &env, 1.0, 1);
    step_at(&mut bat, &env, 0.6, 1);
    bat.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(None),
    })
    .expect("the layer is not tripped and can be removed");
    step_at(&mut bat, &env, 0.6, 1);

    assert_eq!(
        bat.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
        Some(2.0),
        "the distinct post-recovery excursion must be counted"
    );
}

/// The trip latch is a safety state: a live update cannot remove the layer
/// holding it.
#[test]
fn a_live_update_cannot_remove_the_grid_code_layer_while_tripped() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    step_at(&mut bat, &env, 0.6, 900);
    assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    let err = bat
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(None),
        })
        .expect_err("a tripped layer cannot be removed live");
    assert!(err.to_string().contains("tripped"), "{err}");
    assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert!(bat.resolved_der().is_some());
}

/// The resolved read-back reports the runtime priority pin.
#[test]
fn resolved_der_reports_the_runtime_priority_pin() {
    let (mut bat, _env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    let default_resolved = bat.resolved_der().expect("configured");
    assert_eq!(default_resolved.inverter_priority, InverterPriority::Var);
    bat.apply_control(&ControlSignal::InverterPriorityMode {
        priority: InverterPriority::Cpf,
    })
    .unwrap();
    let pinned = bat.resolved_der().expect("configured");
    assert_eq!(pinned.inverter_priority, InverterPriority::Cpf);
}

// -- Checkpointing the live DER state. --

/// A checkpoint restores the live rating, priority pin, reactive authority,
/// and grid-code controller state; a v5 blob is refused.
#[test]
fn a_checkpoint_restores_the_live_der_state_and_refuses_prior_versions() {
    let (mut bat, env) = ac_voltage_battery(Some(VoltVarSettings::default()), None, None);
    bat.apply_control(&ControlSignal::InverterPriorityMode {
        priority: InverterPriority::Cpf,
    })
    .unwrap();
    bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 2_500.0 })
        .unwrap();
    step_at(&mut bat, &env, 1.05, 60);
    let state = bat.save_state().expect("the state saves");
    assert_eq!(Battery::checkpoint_version(), 7);

    for prior in [5u32, 6u32] {
        let mut stale = state.clone();
        stale[..4].copy_from_slice(&prior.to_le_bytes());
        let err = bat
            .load_state(&stale)
            .expect_err("a prior-version blob is refused, not migrated");
        assert!(err.to_string().contains(&format!("blob={prior}")), "{err}");
    }

    let (mut restored, _) = ac_voltage_battery(Some(VoltVarSettings::default()), None, None);
    restored.load_state(&state).expect("the state restores");
    assert_eq!(restored.inverter_capacity_va(), Some(5_000.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);
    let (_p, q_var) = step_at(&mut restored, &env, 1.05, 60);
    approx_eq(q_var, 2_500.0);
    approx_eq(restored.telemetry().get(tk::Q_SOURCE).unwrap(), 1.0);
}

/// Restoring over an inverter that already ran must publish the checkpoint's
/// controller state in both directions, not the destination's previous trip
/// outcome or a freshly initialized online default.
#[test]
fn a_checkpoint_replaces_the_previous_step_outcome() {
    let settings = category_iii(Some(instant_volt_var()), None, None);
    let (mut online, env) = ac_battery(Some(settings.clone()), |_| {});
    online
        .apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    step_at(&mut online, &env, 1.0, 60);
    let online_state = online.save_state().expect("the online state saves");

    let (mut tripped_target, _) = ac_battery(Some(settings.clone()), |_| {});
    step_at(&mut tripped_target, &env, 0.6, 900);
    assert_eq!(
        tripped_target.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0)
    );
    tripped_target
        .load_state(&online_state)
        .expect("the online state loads over a tripped destination");
    assert_eq!(
        (
            tripped_target.telemetry().get(tk::DER1547_TRIPPED),
            tripped_target.telemetry().get(tk::DER1547_TRIP_REASON),
            tripped_target.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
            tripped_target.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
            tripped_target.telemetry().get(tk::DER1547_FW_ADJ_PU),
        ),
        (Some(0.0), Some(0.0), Some(0.0), Some(0.0), Some(0.0))
    );

    let (mut tripped_source, _) = ac_battery(Some(settings.clone()), |_| {});
    step_at(&mut tripped_source, &env, 0.6, 900);
    let tripped_state = tripped_source
        .save_state()
        .expect("the tripped state saves");
    let (mut online_target, _) = ac_battery(Some(settings), |_| {});
    online_target
        .apply_control(&power_setpoint(2_000.0))
        .unwrap();
    let (p_w, q_var) = step_at(&mut online_target, &env, 1.08, 60);
    assert!(
        p_w > 0.0 && q_var > 0.0,
        "the destination has prior active and reactive outcomes"
    );
    online_target
        .load_state(&tripped_state)
        .expect("the tripped state loads over an online destination");
    assert_eq!(
        (
            online_target.telemetry().get(tk::DER1547_TRIPPED),
            online_target.telemetry().get(tk::DER1547_TRIP_REASON),
        ),
        (
            tripped_source.telemetry().get(tk::DER1547_TRIPPED),
            tripped_source.telemetry().get(tk::DER1547_TRIP_REASON),
        )
    );
    assert_eq!(
        (
            online_target.telemetry().get(tk::ACTIVE_POWER_KW),
            online_target.telemetry().get(tk::REACTIVE_POWER_KVAR),
        ),
        (Some(0.0), Some(0.0)),
        "restore-instant zero flows must not retain the destination's delivery"
    );
}

/// A disconnected battery publishes no reactive source at restore, rather
/// than inferring an online Volt-VAR response from the profile alone.
#[test]
fn a_checkpoint_restores_the_offline_reactive_source() {
    let (mut source, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    source.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (p_w, q_var) = step_at(&mut source, &env, 1.08, 60);
    assert!(p_w > 0.0 && q_var > 0.0);
    assert_eq!(source.telemetry().get(tk::Q_SOURCE), Some(4.0));
    source
        .apply_control(&ControlSignal::GridConnect { connected: false })
        .unwrap();
    assert_eq!(
        source.update_control(&env),
        source.core_output().state.operating_mode.unwrap(),
        "a between-step control does not rewrite the last published step outcome"
    );
    let state = source.save_state().expect("the offline state saves");

    let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    step_at(&mut restored, &env, 1.08, 60);
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(4.0));

    restored
        .load_state(&state)
        .expect("the offline state loads");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(0.0));
    assert_eq!(
        restored.core_output().state.operating_mode,
        Some(OperatingMode::Standby)
    );
    assert_eq!(restored.save_state().expect("the state saves"), state);
}

/// A reconnect between steps refreshes the offline zero back to the live
/// authority, so an immediate checkpoint restores the online source.
#[test]
fn a_reconnect_refreshes_the_immediate_checkpoint_reactive_source() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    step_at(&mut bat, &env, 1.08, 60);
    assert_eq!(bat.telemetry().get(tk::Q_SOURCE), Some(4.0));
    bat.apply_control(&ControlSignal::GridConnect { connected: false })
        .unwrap();
    assert_eq!(bat.telemetry().get(tk::Q_SOURCE), Some(0.0));
    bat.apply_control(&ControlSignal::GridConnect { connected: true })
        .unwrap();
    let state = bat.save_state().expect("the reconnected state saves");

    let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    restored
        .load_state(&state)
        .expect("the reconnected state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(4.0));
}

/// Reactive authority changes between steps refresh the persisted source,
/// so an immediate checkpoint always restores under the new authority.
#[test]
fn reactive_authority_changes_keep_immediate_checkpoints_restorable() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    step_at(&mut bat, &env, 1.08, 60);
    let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);

    bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let state = bat.save_state().expect("the external-Q state saves");
    restored
        .load_state(&state)
        .expect("the external-Q state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(1.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);

    bat.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();
    let state = bat.save_state().expect("the power-factor state saves");
    restored
        .load_state(&state)
        .expect("the power-factor state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(2.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);

    bat.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let state = bat.save_state().expect("the released state saves");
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
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    bat.update_der(&DerUpdate {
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
    let state = bat.save_state().expect("the state saves");

    let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    restored.load_state(&state).expect("the state restores");
    assert_eq!(restored.inverter_capacity_va(), Some(6_000.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);
    let (_p, q_var) = step_at(&mut restored, &env, 1.08, 60);
    approx_eq(q_var, 1_800.0);

    bat.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(None),
    })
    .expect("the removal is valid");
    let removed = bat.save_state().expect("the state saves");
    restored.load_state(&removed).expect("the state restores");
    assert!(restored.resolved_der().is_none());
}

/// A live profile change refreshes the published source, so an immediate
/// checkpoint cannot carry a removed curve's authority into restoration.
#[test]
fn a_live_profile_change_keeps_the_checkpoint_reactive_source_consistent() {
    let (mut bat, env) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    step_at(&mut bat, &env, 1.08, 60);
    assert_eq!(bat.telemetry().get(tk::Q_SOURCE), Some(4.0));

    bat.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
    })
    .expect("the profile replacement is valid");
    let state = bat.save_state().expect("the post-update state saves");

    let (mut restored, env) = ac_voltage_battery(None, Some(instant_volt_watt()), None);
    restored
        .load_state(&state)
        .expect("the post-update checkpoint restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(0.0));
    let (_p, q_var) = step_at(&mut restored, &env, 1.0, 60);
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(0.0));
    approx_eq(q_var, 0.0);
}

/// A checkpoint the restoring battery cannot run is refused before mutating.
#[test]
fn a_checkpoint_the_battery_cannot_run_is_refused_before_mutating() {
    let (bat, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    let state = bat.save_state().expect("the state saves");

    let (mut restored, env) = ac_battery(
        Some(category_iii(Some(instant_volt_var()), None, None)),
        |cfg| {
            cfg.max_charge_w = 6_000.0;
            cfg.max_discharge_w = 6_000.0;
            cfg.inverter_capacity_va = Some(6_000.0);
        },
    );
    let before = restored.save_state().expect("the state saves");
    let err = restored
        .load_state(&state)
        .expect_err("a checkpoint below the active rating is refused");
    assert!(err.to_string().contains("inverter_capacity_va"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
    let (p_w, _q) = step_at(&mut restored, &env, 1.0, 60);
    approx_eq(p_w, 0.0);
}

/// A non-finite external setpoint is rejected before any live field changes.
#[test]
fn a_checkpoint_rejects_a_nonfinite_external_setpoint_before_mutating() {
    let (source, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    let state = source.save_state().expect("the valid state saves");
    let mut decoded: super::super::BatteryCheckpoint = crate::load_versioned(
        &state,
        Battery::checkpoint_version(),
        "Battery",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    decoded.reactive_mode = ReactiveControlMode::ExternalQ;
    decoded.q_setpoint_var = Some(f64::NAN);
    decoded.q_setpoint_source = 1;
    let malformed = crate::try_save_versioned(&decoded, Battery::checkpoint_version(), "Battery")
        .expect("the malformed fixture serializes");

    let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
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
}

/// A snapshot the restoring equipment cannot run (wrong profile for its
/// technology) is refused before mutating.
#[test]
fn a_checkpoint_with_an_invalid_controller_snapshot_is_refused_before_mutating() {
    let (source, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    let state = source.save_state().expect("the valid state saves");
    let mut decoded: super::super::BatteryCheckpoint = crate::load_versioned(
        &state,
        Battery::checkpoint_version(),
        "Battery",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    if let Some(snapshot) = decoded.der1547.as_mut() {
        snapshot.voltage.vv_q_lpf_var = f64::NAN;
    }
    let malformed = crate::try_save_versioned(&decoded, Battery::checkpoint_version(), "Battery")
        .expect("the malformed fixture serializes");
    let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    let before = restored.save_state().expect("the state saves");
    let err = restored
        .load_state(&malformed)
        .expect_err("a non-finite filter state is rejected");
    assert!(err.to_string().contains("volt-var"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
}

/// Malformed reactive authority tuples and q_source / reactive_online
/// mismatches are rejected before any live Battery field changes.
#[test]
fn a_checkpoint_rejects_inconsistent_reactive_authority_and_source_before_mutating() {
    let (source, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
    let state = source.save_state().expect("the valid state saves");

    let authority_cases = [
        (ReactiveControlMode::Automatic, Some(1_000.0), 1),
        (ReactiveControlMode::PowerFactor, Some(1_000.0), 1),
        (ReactiveControlMode::ExternalQ, None, 1),
        (ReactiveControlMode::ExternalQ, Some(0.0), 0),
    ];
    for (mode, setpoint, source_code) in authority_cases {
        let mut decoded: super::super::BatteryCheckpoint = crate::load_versioned(
            &state,
            Battery::checkpoint_version(),
            "Battery",
            source.descriptor().id,
        )
        .expect("the valid checkpoint decodes");
        decoded.reactive_mode = mode;
        decoded.q_setpoint_var = setpoint;
        decoded.q_setpoint_source = source_code;
        let malformed =
            crate::try_save_versioned(&decoded, Battery::checkpoint_version(), "Battery")
                .expect("the malformed fixture serializes");

        let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
        restored
            .apply_control(&ControlSignal::PowerLimit {
                max_power_w: 1_234.0,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        let before = restored.save_state().expect("the state saves");
        let err = restored
            .load_state(&malformed)
            .expect_err("an inconsistent reactive authority is rejected");
        assert!(err.to_string().contains("reactive authority"), "{err}");
        assert_eq!(restored.save_state().expect("the state saves"), before);
    }

    // Mismatches between reactive_online and published q_source.
    let source_cases = [
        // Offline inverter claiming an active Volt-VAR source.
        (false, 4.0),
        // Online Volt-VAR inverter claiming zero source.
        (true, 0.0),
        // Online Volt-VAR inverter claiming an external setpoint source.
        (true, 1.0),
    ];
    for (online, q_source) in source_cases {
        let mut decoded: super::super::BatteryCheckpoint = crate::load_versioned(
            &state,
            Battery::checkpoint_version(),
            "Battery",
            source.descriptor().id,
        )
        .expect("the valid checkpoint decodes");
        decoded.reactive_mode = ReactiveControlMode::Automatic;
        decoded.q_setpoint_var = None;
        decoded.q_setpoint_source = 0;
        decoded.reactive_online = online;
        decoded.q_source = q_source;
        let malformed =
            crate::try_save_versioned(&decoded, Battery::checkpoint_version(), "Battery")
                .expect("the malformed fixture serializes");

        let (mut restored, _) = ac_voltage_battery(Some(instant_volt_var()), None, None);
        restored
            .apply_control(&ControlSignal::PowerLimit {
                max_power_w: 1_234.0,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        let before = restored.save_state().expect("the state saves");
        let err = restored
            .load_state(&malformed)
            .expect_err("a mismatched q_source / reactive_online tuple is rejected");
        assert!(err.to_string().contains("reactive source"), "{err}");
        assert_eq!(restored.save_state().expect("the state saves"), before);
    }
}

/// With `q_at_night = false`, Volt-Watt curtailing an active Battery export to
/// zero at `1.10 pu` must still deliver Volt-VAR absorption on both AC-coupled
/// and DC-coupled hybrid topologies, while a genuinely idle pack delivers zero.
#[test]
fn volt_var_with_q_at_night_false_absorbs_when_volt_watt_curtails_to_zero() {
    let vv = VoltVarSettings {
        q_at_night: Some(false),
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    };
    let vw = instant_volt_watt();

    // AC-coupled battery actively discharging before Volt-Watt curtails it to 0.
    let (mut ac, env) = ac_voltage_battery(Some(vv.clone()), Some(vw.clone()), None);
    ac.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (p_110, q_110) = step_at(&mut ac, &env, 1.10, 60);
    approx_eq(p_110, 0.0);
    approx_eq(q_110, 2_200.0);

    // Genuinely idle AC-coupled battery with q_at_night = false delivers 0 var.
    ac.apply_control(&power_setpoint(0.0)).unwrap();
    let (p_idle, q_idle) = step_at(&mut ac, &env, 1.10, 60);
    approx_eq(p_idle, 0.0);
    approx_eq(q_idle, 0.0);

    // DC-coupled hybrid exporting PV surplus before Volt-Watt curtails it to 0.
    let (mut hybrid, hybrid_env) = hybrid_battery_with(
        Some(category_iii(Some(vv), Some(vw), None)),
        5_000.0,
        |cfg| {
            // Start full so sunlit PV surplus exports through the shared
            // inverter instead of charging the pack.
            cfg.initial_soc = Some(0.95);
        },
    );
    let (p_h, q_h) = step_at(&mut hybrid, &hybrid_env, 1.10, 60);
    approx_eq(p_h, 0.0);
    approx_eq(q_h, 0.44 * hybrid.inverter_capacity_va().unwrap());
}

/// A cold-locked pack whose discharge temperature derate is zero commits no
/// active throughput even without Volt-Watt curtailment, so `q_at_night = false`
/// must keep Volt-VAR idle at `1.10 pu` rather than treating the un-derated
/// setpoint as active throughput.
#[test]
fn cold_locked_battery_honours_q_at_night_false_under_volt_watt_curtailment() {
    let vv = VoltVarSettings {
        q_at_night: Some(false),
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    };
    let vw = instant_volt_watt();
    let (mut bat, env) = ac_battery(Some(category_iii(Some(vv), Some(vw), None)), |cfg| {
        cfg.initial_cell_temp_c = Some(25.0);
        cfg.min_discharge_temp_c = Some(40.0);
        cfg.full_power_temp_c = Some(50.0);
    });
    bat.apply_control(&power_setpoint(-3_000.0)).unwrap();
    let (p_w, q_var) = step_at(&mut bat, &env, 1.10, 60);
    approx_eq(p_w, 0.0);
    assert_eq!(
        q_var, 0.0,
        "cold-locked pack delivers no active throughput, so q_at_night = false must idle vars"
    );
}

/// The resolved read-back of a configured profile reports the storage
/// technology and the priority it runs.
#[test]
fn resolved_der_reports_the_storage_technology() {
    let (bat, _) = ac_voltage_battery(None, Some(instant_volt_watt()), None);
    let resolved: ResolvedDer1547 = bat.resolved_der().expect("configured");
    assert_eq!(resolved.technology, Der1547Technology::EnergyStorage);
    assert_eq!(resolved.inverter_priority, InverterPriority::Watt);
}

// -- DC-coupled hybrid voltage response and pre-commit circle. --

fn sunny_hybrid_env(dc_pv: &crate::pv::config::DcPvConfig, direct_w_m2: f64) -> EnvironmentState {
    let mut env = env_with_pv_surface(dc_pv);
    for surface in &mut env.weather.solar_irradiance {
        surface.direct_w_m2 = direct_w_m2;
        surface.diffuse_w_m2 = 0.0;
        surface.reflected_w_m2 = 0.0;
        surface.angle_of_incidence_rad = 0.0;
    }
    env.weather.dni_w_m2 = direct_w_m2;
    env.weather.solar_altitude_deg = 45.0;
    env.weather.solar_azimuth_deg = 180.0;
    env
}

fn darken_hybrid_env(env: &mut EnvironmentState) {
    for surface in &mut env.weather.solar_irradiance {
        surface.direct_w_m2 = 0.0;
    }
    env.weather.dni_w_m2 = 0.0;
}

fn hybrid_battery_with(
    der_1547: Option<Der1547Settings>,
    dc_capacity_w: f64,
    configure: impl FnOnce(&mut BatteryConfig),
) -> (Battery, EnvironmentState) {
    let mut dc_pv = hybrid_dc_pv();
    dc_pv.capacity_w = dc_capacity_w;
    let env = sunny_hybrid_env(&dc_pv, 1_000.0);
    let mut cfg = battery_config_fields();
    cfg.standby_power_w = Some(0.0);
    cfg.self_discharge_pct_per_day = Some(0.0);
    cfg.initial_cell_temp_c = Some(25.0);
    cfg.inverter_efficiency = Some(1.0);
    cfg.charge_efficiency = Some(1.0);
    cfg.discharge_efficiency = Some(1.0);
    cfg.dc_dc_efficiency = Some(1.0);
    cfg.dc_pv = Some(dc_pv);
    cfg.inverter_ac_limit_w = Some(5_000.0);
    cfg.inverter_capacity_va = Some(5_000.0);
    cfg.der_1547 = der_1547;
    configure(&mut cfg);
    let config = EquipmentConfig::from_typed("Test Battery".into(), "Battery".into(), cfg).unwrap();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).unwrap();
    (bat, env)
}

/// A hybrid stays reactive 24/7 as a STATCOM at zero active throughput.
#[test]
fn a_hybrid_stays_reactive_at_idle_across_the_voltage_band() {
    let (mut bat, mut env) = hybrid_battery_with(
        Some(category_iii(Some(instant_volt_var()), None, None)),
        5_000.0,
        |_| {},
    );
    darken_hybrid_env(&mut env);
    let (p_w, q_var) = step_at(&mut bat, &env, 1.08, 60);
    approx_eq(p_w, 0.0);
    approx_eq(q_var, 2_200.0);
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
}

/// A tripped hybrid ceases reactive delivery without losing the auxiliary
/// supply provided by its energized AC bus.
#[test]
fn a_tripped_hybrid_delivers_zero_vars_and_keeps_live_bus_standby() {
    let (mut bat, mut env) = hybrid_battery_with(Some(cat2_settings()), 5_000.0, |cfg| {
        cfg.standby_power_w = Some(10.0);
    });
    darken_hybrid_env(&mut env);
    bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let (_p, q) = step_at(&mut bat, &env, 1.0, 900);
    approx_eq(q, 1_000.0);

    let (p, q) = step_at(&mut bat, &env, 0.6, 900);
    assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    approx_eq(p, 10.0);
    approx_eq(q, 0.0);
}

/// A hybrid's signed Volt-Watt preserves an existing charge at the default
/// ceiling and requests charging for a custom negative `p2_pu`.
#[test]
fn a_hybrid_signed_volt_watt_preserves_and_requests_charging() {
    let (mut bat, mut env) = hybrid_battery_with(
        Some(category_iii(None, Some(instant_volt_watt()), None)),
        5_000.0,
        |_| {},
    );
    darken_hybrid_env(&mut env);
    bat.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (p_charge, _q) = step_at(&mut bat, &env, 1.10, 60);
    approx_eq(p_charge, 2_000.0);

    let charging = VoltWattSettings {
        p1_pu: Some(1.0),
        p2_pu: Some(-0.5),
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    };
    let (mut request, mut request_env) = hybrid_battery_with(
        Some(category_iii(None, Some(charging), None)),
        5_000.0,
        |_| {},
    );
    darken_hybrid_env(&mut request_env);
    let (p_w, _q) = step_at(&mut request, &request_env, 1.10, 60);
    assert!(p_w > 0.0, "the negative ceiling requests charging: {p_w}");
    approx_eq(p_w, 2_500.0);
    approx_eq(
        request.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(),
        -0.5,
    );
}

/// On the DC-coupled hybrid the pre-commit circle limits the shared
/// inverter's active ceiling before the energy commit, and the PV output the
/// lower ceiling would have exported is recovered into the pack instead of
/// clipped, with harvest and first-law energy conserved.
#[test]
fn hybrid_precommit_circle_recovers_pv_clipping_into_the_pack() {
    let settings = Some(category_iii(Some(instant_volt_var()), None, None));
    let (mut nominal, nominal_env) = hybrid_battery_with(settings.clone(), 10_000.0, |_| {});
    nominal.apply_control(&power_setpoint(500.0)).unwrap();
    let mut nominal_ports = PortSlots::default();
    nominal
        .step(&nominal_env, Duration::from_secs(60), &mut nominal_ports)
        .unwrap();
    let nominal_export = -nominal_ports.electrical.net_active_w();
    assert!(
        nominal_export > 4_000.0,
        "fixture exports near the rating: {nominal_export} W"
    );

    let (mut bat, env) = hybrid_battery_with(settings, 10_000.0, |_| {});
    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 500.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 3_000.0 })
        .unwrap();
    let soc_before = bat.soc;
    let (p_w, q_var) = step_at(&mut bat, &env, 1.0, 60);
    approx_eq(p_w, -4_000.0);
    approx_eq(q_var, 3_000.0);
    assert!((p_w * p_w + q_var * q_var - 25_000_000.0).abs() < 1e-3);
    let soc_delta = bat.soc - soc_before;
    assert!(soc_delta > 0.0);
    let pv_to_battery = bat.telemetry().get("pv_to_battery_dc_kw").unwrap();
    assert!(
        pv_to_battery > 1_000.0,
        "the curtailment of AC export is recovered into the pack: {pv_to_battery} W"
    );
    let pv_to_grid = bat.telemetry().get("pv_to_grid_kw").unwrap();
    approx_eq(pv_to_grid * 1.0, 4_000.0);
    assert!(nominal_export >= 4_000.0);
    assert!(
        nominal.telemetry().get("pv_to_battery_dc_kw").unwrap() < pv_to_battery,
        "the reactive ceiling routes more PV into the pack"
    );

    // Harvest conservation and the first law of energy accounting.
    let h_dc = bat.telemetry().get("dc_available_kw").unwrap();
    let pv_to_load = bat.telemetry().get("pv_to_load_kw").unwrap();
    let inverter_clip = bat.telemetry().get("inverter_clipping_kw").unwrap();
    let curtailment = bat.telemetry().get("curtailment_kw").unwrap();
    let harvest_residual =
        h_dc - (pv_to_load + pv_to_battery + pv_to_grid + inverter_clip + curtailment);
    assert!(
        harvest_residual.abs() < 1e-9,
        "PV harvest not conserved: residual {harvest_residual} W"
    );
    let h_used = h_dc - (inverter_clip + curtailment);
    let first_law_residual = h_used + p_w - pv_to_battery;
    assert!(
        first_law_residual.abs() < 1e-9,
        "hybrid first law not conserved: residual {first_law_residual} W"
    );
    let cell_energy_j = pv_to_battery * 60.0;
    assert!(
        (soc_delta * bat.capacity_j - cell_energy_j).abs() < 1e-3,
        "pack energy follows the committed cell power"
    );
}

/// The hybrid priority pin changes the pre-commit circle: Watt holds the
/// active export and clips vars, Var holds the vars and yields active power,
/// and Cpf scales both to the apparent rating.
#[test]
fn hybrid_precommit_circle_honours_each_inverter_priority() {
    let settings = Some(category_iii(Some(instant_volt_var()), None, None));
    let run = |priority: InverterPriority| {
        let (mut bat, env) = hybrid_battery_with(settings.clone(), 10_000.0, |_| {});
        bat.apply_control(&ControlSignal::InverterPriorityMode { priority })
            .unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 500.0,
            reactive_power_var: Some(3_000.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        step_at(&mut bat, &env, 1.0, 60)
    };

    let (p_watt, q_watt) = run(InverterPriority::Watt);
    approx_eq(p_watt, -5_000.0);
    approx_eq(q_watt, 0.0);

    let (p_var, q_var) = run(InverterPriority::Var);
    approx_eq(p_var, -4_000.0);
    approx_eq(q_var, 3_000.0);

    let (p_cpf, q_cpf) = run(InverterPriority::Cpf);
    let scale = 5_000.0 / (5_000.0_f64 * 5_000.0 + 3_000.0 * 3_000.0).sqrt();
    approx_eq(p_cpf, -5_000.0 * scale);
    approx_eq(q_cpf, 3_000.0 * scale);
    assert!((p_cpf * p_cpf + q_cpf * q_cpf - 25_000_000.0).abs() < 1e-3);
}

/// A live hybrid update preserves SOC, thermal state, and the DC PV harvest
/// and soiling state.
#[test]
fn a_hybrid_live_der_update_preserves_pack_and_harvest_state() {
    let settings = Some(category_iii(Some(instant_volt_var()), None, None));
    let (mut bat, env) = hybrid_battery_with(settings, 5_000.0, |_| {});
    let mut ports = PortSlots::default();
    for _ in 0..3 {
        bat.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    }
    let soc = bat.soc;
    let temp = bat.telemetry().get(tk::CELL_TEMP_C).unwrap();
    let soiling = bat.telemetry().get(tk::SOILING_RATIO).unwrap();
    let cycles = bat.telemetry().get(tk::CYCLE_COUNT).unwrap();
    let fade = bat.telemetry().get(tk::CAPACITY_FADE_PCT).unwrap();

    bat.update_der(&DerUpdate {
        inverter_capacity_va: Some(5_500.0),
        der_1547: Some(Some(category_iii(None, Some(instant_volt_watt()), None))),
    })
    .expect("the hybrid update is valid");
    assert_eq!(bat.inverter_capacity_va(), Some(5_500.0));
    assert_eq!(bat.soc, soc);
    assert_eq!(bat.telemetry().get(tk::CELL_TEMP_C).unwrap(), temp);
    assert_eq!(bat.telemetry().get(tk::SOILING_RATIO).unwrap(), soiling);
    assert_eq!(bat.telemetry().get(tk::CYCLE_COUNT).unwrap(), cycles);
    assert_eq!(bat.telemetry().get(tk::CAPACITY_FADE_PCT).unwrap(), fade);
}

/// `ReactiveModeRelease` restores the configured power-factor baseline when
/// no Volt-VAR curve is configured, and the source channel names each
/// reactive authority.
#[test]
fn reactive_release_restores_the_baseline_power_factor_and_sources() {
    let (mut bat, env) = ac_battery(None, |cfg| {
        cfg.power_factor = Some(0.9);
    });
    bat.apply_control(&power_setpoint(2_000.0)).unwrap();
    let (_p, baseline_q) = step_at(&mut bat, &env, 1.0, 60);
    approx_eq(baseline_q, 2_000.0 * 0.9_f64.acos().tan());
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);

    bat.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();
    let (_p, commanded_q) = step_at(&mut bat, &env, 1.0, 60);
    approx_eq(commanded_q, 2_000.0 * 0.8_f64.acos().tan());
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);

    bat.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (_p, restored_q) = step_at(&mut bat, &env, 1.0, 60);
    approx_eq(restored_q, baseline_q);
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);
    approx_eq(bat.resolved_zip().expect("reactive ZIP").pf, 0.9);

    bat.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 2_000.0,
        reactive_power_var: Some(750.0),
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let (_p, q_var) = step_at(&mut bat, &env, 1.0, 60);
    approx_eq(q_var, 750.0);
    approx_eq(bat.telemetry().get(tk::Q_SOURCE).unwrap(), 3.0);
}
