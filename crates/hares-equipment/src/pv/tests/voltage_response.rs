//! Behavioural tests for the PV autonomous voltage response, reactive
//! arbitration, live DER reconfiguration, and DER checkpoint state.

use std::time::Duration;

use hares_types::{
    ControlSignal, EnvironmentState, InverterPriority, OperatingMode, PortSlots, SurfaceIrradiance,
    telemetry_keys as tk,
};

use super::super::{Equipment, EquipmentConfig, PV, surface_id_for_orientation};
use super::{
    approx_eq, base_pv_typed_config, config_single, env_with_surfaces, env_with_surfaces_full,
    make_inverter_pv,
};
use crate::der1547::Der1547Settings;
use crate::der1547_voltage::{VoltVarSettings, VoltWattSettings};
use crate::{DerUpdate, ReactiveControlMode};

// -- The autonomous voltage response (Volt-VAR / Volt-Watt) and the
//    reactive arbitration that selects it. --

/// The Category B Volt-VAR curve with the algebraically exact QSTS
/// response time, so a request is its curve value on the step it starts.
fn instant_volt_var() -> VoltVarSettings {
    VoltVarSettings {
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    }
}

/// The Category B Volt-Watt ceiling with the exact QSTS response time.
fn instant_volt_watt() -> VoltWattSettings {
    VoltWattSettings {
        open_loop_response_time_s: Some(0.0),
        ..Default::default()
    }
}

/// A PV at full sun through the fixture's 5 kW array, whose IEEE 1547
/// Category III profile carries the given voltage response and whose
/// inverter carries the given active and apparent-power ratings.
fn voltage_response_pv(
    volt_var: Option<VoltVarSettings>,
    volt_watt: Option<VoltWattSettings>,
    priority: Option<InverterPriority>,
    inverter_capacity_w: f64,
    inverter_capacity_va: f64,
) -> (PV, EnvironmentState) {
    let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let mut typed = base_pv_typed_config();
    typed.equipment_id = Some(31);
    typed.inverter_efficiency = Some(1.0);
    typed.system_losses_fraction = Some(0.0);
    typed.inverter_capacity_w = Some(inverter_capacity_w);
    typed.inverter_capacity_va = Some(inverter_capacity_va);
    typed.power_factor = Some(1.0);
    typed.der_1547 = Some(Der1547Settings {
        category: Some(crate::der1547::Der1547Category::CatIII),
        grid_code: None,
        overrides: None,
        volt_var,
        volt_watt,
        priority,
    });
    let cfg = EquipmentConfig::from_typed("PV VV".to_string(), "PV".to_string(), typed)
        .expect("the voltage-response profile resolves");
    let env = env_with_surfaces_full(
        vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 1_000.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }],
        25.0,
        1.0,
    );
    let mut pv = PV::new(cfg.clone());
    pv.init(&cfg, &env).expect("PV initialises");
    (pv, env)
}

fn darkened(env: &EnvironmentState) -> EnvironmentState {
    let mut dark = env.clone();
    for surface in &mut dark.weather.solar_irradiance {
        surface.direct_w_m2 = 0.0;
        surface.diffuse_w_m2 = 0.0;
        surface.reflected_w_m2 = 0.0;
    }
    dark
}

/// Steps `pv` one interval on a bus held at `voltage_pu`, returning the
/// published `(active_w, reactive_var)`.
fn step_at(pv: &mut PV, env: &EnvironmentState, voltage_pu: f64, dt: Duration) -> (f64, f64) {
    let mut stepped = env.clone();
    stepped.grid.voltage_pu = voltage_pu;
    let mut ports = PortSlots::default();
    pv.step(&stepped, dt, &mut ports).expect("PV steps");
    (
        pv.telemetry().get(tk::AC_POWER_KW).unwrap(),
        pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap(),
    )
}

/// An omitted apparent-power rating resolves to the effective
/// active-power rating: the explicit AC rating, else the array's DC
/// capacity at the 1:1 default.
#[test]
fn an_omitted_apparent_power_rating_resolves_to_the_active_rating() {
    for (inverter_capacity_w, expected_va) in [(None, 5000.0), (Some(4200.0), 4200.0)] {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut typed = base_pv_typed_config();
        typed.equipment_id = Some(32);
        typed.inverter_capacity_w = inverter_capacity_w;
        typed.inverter_capacity_va = None;
        let cfg = EquipmentConfig::from_typed("PV VA".to_string(), "PV".to_string(), typed)
            .expect("the active rating is inside the accepted DC/AC window");
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).expect("PV initialises");
        assert_eq!(pv.inverter_capacity_va(), Some(expected_va));
    }
}

/// The resolved curve governs the reactive output across the standard's
/// voltage band, in the bus convention: `+Q` absorbs on an over-voltage and
/// `-Q` injects on an under-voltage, and the internal channel reports the
/// same request in IEEE per unit.
#[test]
fn the_volt_var_curve_governs_the_reactive_output_across_the_voltage_band() {
    let (mut pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    for (v_pu, expected_injection_pu) in [
        (0.92, 0.44),
        (0.95, 0.22),
        (1.0, 0.0),
        (1.05, -0.22),
        (1.08, -0.44),
    ] {
        let (p_w, q_var) = step_at(&mut pv, &env, v_pu, Duration::from_secs(60));
        assert!(p_w > 0.0, "the array keeps generating at {v_pu} pu");
        assert!(
            (q_var - (-expected_injection_pu * 5000.0)).abs() < 1e-6,
            "{v_pu} pu: Q = {q_var} var, expected {} var",
            -expected_injection_pu * 5000.0
        );
        assert!(
            (pv.telemetry().get(tk::DER1547_VV_Q_PU).unwrap() - expected_injection_pu).abs() < 1e-9,
            "{v_pu} pu: the request channel carries the curve value"
        );
        approx_eq(
            pv.telemetry().get(tk::Q_SOURCE).unwrap(),
            crate::der1547_voltage::Q_SOURCE_VOLT_VAR,
        );
    }
    // Without a Volt-Watt curve the ceiling channel reports no limit.
    approx_eq(pv.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.0);
}

/// The Volt-Watt ceiling caps the injection on an over-voltage and backs
/// the DC operating point out with it, so the array is not shown producing
/// energy the inverter curtailed. The ceiling stays in force while an
/// external reactive command drives the inverter.
#[test]
fn the_volt_watt_ceiling_curtails_the_array_and_its_dc_operating_point() {
    let (mut pv, env) = voltage_response_pv(None, Some(instant_volt_watt()), None, 5000.0, 5000.0);
    let (p_normal_w, q_normal_var) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    assert!(
        p_normal_w > 2500.0,
        "the fixture array exceeds half its rating"
    );
    approx_eq(q_normal_var, 0.0);
    approx_eq(pv.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 1.0);

    // Half way from V1 (1.06 pu) to V2 (1.10 pu): half the active rating.
    let (p_half_w, _q) = step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    approx_eq(p_half_w, 2500.0);
    approx_eq(pv.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);
    approx_eq(pv.telemetry().get(tk::DC_POWER_KW).unwrap(), 2500.0);
    approx_eq(pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(), 0.0);

    // An external reactive command replaces the reactive authority, not
    // the active-power ceiling.
    pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1000.0 })
        .unwrap();
    let (p_with_q_w, q_var) = step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    approx_eq(p_with_q_w, 2500.0);
    approx_eq(q_var, 1000.0);
    approx_eq(pv.telemetry().get(tk::Q_SOURCE).unwrap(), 1.0);

    // At V2 the ceiling is zero export, and so is the extraction.
    pv.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (p_none_w, _q) = step_at(&mut pv, &env, 1.10, Duration::from_secs(60));
    approx_eq(p_none_w, 0.0);
    approx_eq(pv.telemetry().get(tk::DC_POWER_KW).unwrap(), 0.0);
}

/// Volt-Watt composes with the hardware's active-power clip without
/// erasing its energy account: an oversized array delivers the same AC and
/// DC as the legacy inverter, and both report the clipped remainder.
#[test]
fn volt_watt_preserves_hardware_clipping_at_the_active_rating() {
    let (mut legacy, legacy_env) = make_inverter_pv(3000.0);
    let (legacy_p_w, _q) = step_at(&mut legacy, &legacy_env, 1.0, Duration::from_secs(60));
    let legacy_clipping_w = legacy.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
    assert!(legacy_clipping_w > 0.0, "the fixture clips its array");

    let (mut pv, env) = voltage_response_pv(None, Some(instant_volt_watt()), None, 3000.0, 3000.0);
    let (p_w, _q) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));

    approx_eq(p_w, legacy_p_w);
    // The grid-support path backs extraction out to delivered AC (the
    // fixture's efficiency is one), rather than leaving DC at harvest as
    // the legacy hardware clip does.
    approx_eq(pv.telemetry().get(tk::DC_POWER_KW).unwrap(), p_w);
    approx_eq(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(),
        legacy_clipping_w,
    );

    // A deeper Volt-Watt ceiling backs the operating point below the
    // hardware rating, so there is no longer any hardware clipping to book.
    let (p_none_w, _q) = step_at(&mut pv, &env, 1.10, Duration::from_secs(60));
    approx_eq(p_none_w, 0.0);
    approx_eq(pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(), 0.0);
}

/// With a configured voltage response the continuous VA circle delivers
/// the standard's Table 7 Var-priority corner (P = 0.20 and Q = 0.44 of
/// the apparent rating, a power factor of 0.414), which the legacy
/// minimum-power-factor floor would have cut away once the circle binds.
#[test]
fn the_continuous_circle_delivers_the_table_7_var_priority_corner() {
    let (mut pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    pv.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 0.20 * 5000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 0.44 * 5000.0 })
        .unwrap();
    let (p_w, q_var) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    approx_eq(p_w, 1000.0);
    approx_eq(q_var, 2200.0);
    let power_factor = p_w / (p_w * p_w + q_var * q_var).sqrt();
    assert!(
        (power_factor - 0.414).abs() < 5e-4,
        "the Table 7 corner's power factor is 0.414, got {power_factor}"
    );
    approx_eq(pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(), 0.0);
}

/// The legacy limit applies the 0.8 minimum power factor once the request
/// leaves the rating; a configured voltage response holds the reactive
/// request and trades active power for it through the continuous circle.
#[test]
fn a_configured_voltage_response_drops_the_legacy_minimum_power_factor_floor() {
    let requested_var = 0.996 * 5000.0;
    let limit_w = 0.20 * 5000.0;

    let (mut legacy, legacy_env) = make_inverter_pv(5000.0);
    legacy.inverter_priority_override = Some(InverterPriority::Var);
    legacy
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    legacy
        .apply_control(&ControlSignal::ReactiveSetpoint { var: requested_var })
        .unwrap();
    let (_p, legacy_q) = step_at(&mut legacy, &legacy_env, 1.0, Duration::from_secs(60));
    approx_eq(legacy_q, limit_w * libm::tan(libm::acos(0.8)));

    let (mut curve, curve_env) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    curve
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    curve
        .apply_control(&ControlSignal::ReactiveSetpoint { var: requested_var })
        .unwrap();
    let (p_w, q_var) = step_at(&mut curve, &curve_env, 1.0, Duration::from_secs(60));
    // Var priority holds the reactive request and yields the active power
    // the circle leaves for it.
    approx_eq(q_var, requested_var);
    approx_eq(
        p_w,
        (5000.0f64 * 5000.0 - requested_var * requested_var).sqrt(),
    );
    assert!(
        q_var > legacy_q * 5.0,
        "the continuous circle must not apply the legacy floor: {q_var} var vs {legacy_q} var"
    );
}

/// Volt-Watt alone also selects the continuous circle: without a Volt-VAR
/// curve the default remains Watt priority, but the legacy minimum-PF
/// clamp must not cut a reactive request that fits the apparent rating.
#[test]
fn volt_watt_alone_drops_the_legacy_minimum_power_factor_floor() {
    let (mut pv, env) = voltage_response_pv(None, Some(instant_volt_watt()), None, 5000.0, 5000.0);
    pv.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 4800.0 })
        .unwrap();

    let (p_w, q_var) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));

    approx_eq(p_w, 1000.0);
    approx_eq(q_var, 4800.0);
}

/// The circle backs the array's DC operating point out with the active
/// power it delivers, so a reactive-priority trade is not counted as
/// energy the array produced. Watt priority loses no active power to the
/// trade, so its extraction stays at the harvest value.
#[test]
fn the_circle_backs_the_dc_extraction_out_with_the_delivered_active_power() {
    let limit_w = 2000.0;
    let requested_var = 4800.0;

    let (mut baseline, env) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    baseline
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    step_at(&mut baseline, &env, 1.0, Duration::from_secs(60));
    let harvested_dc_w = baseline.telemetry().get(tk::DC_POWER_KW).unwrap();
    assert!(
        harvested_dc_w > limit_w,
        "the fixture array exceeds the limit"
    );

    for priority in [
        InverterPriority::Watt,
        InverterPriority::Var,
        InverterPriority::Cpf,
    ] {
        let (mut pv, env) =
            voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
        pv.inverter_priority_override = Some(priority);
        pv.apply_control(&ControlSignal::PowerLimit {
            max_power_w: limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: requested_var })
            .unwrap();
        let (p_w, q_var) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
        let dc_w = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        assert!(
            p_w * p_w + q_var * q_var <= 5000.0 * 5000.0 + 1e-6,
            "{priority:?}: {p_w} W and {q_var} var inside the circle"
        );
        if priority == InverterPriority::Watt {
            approx_eq(p_w, limit_w);
            assert!(
                (dc_w - harvested_dc_w).abs() < 1e-6,
                "{priority:?}: an active-priority inverter keeps its extraction, \
                     got {dc_w} W against {harvested_dc_w} W"
            );
        } else {
            assert!(
                p_w < limit_w,
                "{priority:?}: the circle yields active power, got {p_w} W"
            );
            assert!(
                (dc_w - p_w).abs() < 1e-6,
                "{priority:?}: the extraction follows the delivered {p_w} W, got {dc_w} W"
            );
        }
    }
}

/// The default priority follows the configured response: Volt-VAR keeps the
/// vars (the point of configuring it), a profile without it keeps the
/// active-power priority, an explicit `Der1547Settings.priority` wins over
/// both, and a runtime `InverterPriorityMode` wins over that.
#[test]
fn the_inverter_priority_defaults_to_the_configured_voltage_response() {
    // An overloaded request reveals the priority a profile runs: Watt
    // holds the 4 kW of active power and takes 3 kvar of headroom, Var
    // holds the 4 kvar and yields the active power, and Cpf scales both
    // to the 5 kVA rating.
    let overload = |mut pv: PV, env: &EnvironmentState| {
        pv.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 4000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 4000.0 })
            .unwrap();
        step_at(&mut pv, env, 1.0, Duration::from_secs(60))
    };

    let (var_pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let (p_w, q_var) = overload(var_pv, &env);
    approx_eq(p_w, 3000.0);
    approx_eq(q_var, 4000.0);

    let (watt_pv, env) = voltage_response_pv(None, Some(instant_volt_watt()), None, 5000.0, 5000.0);
    let (p_w, q_var) = overload(watt_pv, &env);
    approx_eq(p_w, 4000.0);
    approx_eq(q_var, 3000.0);

    let (pinned, env) = voltage_response_pv(
        Some(instant_volt_var()),
        None,
        Some(InverterPriority::Cpf),
        5000.0,
        5000.0,
    );
    // Both components land on the 5 kVA rating at the requested 45
    // degrees: 5000 / sqrt(2) var and watt.
    let (p_w, q_var) = overload(pinned, &env);
    approx_eq(p_w, 5000.0 / 2.0_f64.sqrt());
    approx_eq(q_var, 5000.0 / 2.0_f64.sqrt());

    let (mut live, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    live.apply_control(&ControlSignal::InverterPriorityMode {
        priority: InverterPriority::Watt,
    })
    .unwrap();
    assert_eq!(
        live.resolved_der()
            .expect("the grid-code layer stays configured")
            .inverter_priority,
        InverterPriority::Watt,
        "the resolved read-back reports the runtime priority pin"
    );
    let (p_w, q_var) = overload(live, &env);
    approx_eq(p_w, 4000.0);
    approx_eq(q_var, 3000.0);
}

/// `q_at_night` decides whether a dark array still acts as a STATCOM: the
/// generation-inverter default idles its inverter, and an explicit `true`
/// delivers the curve's reactive request at zero active power.
#[test]
fn the_nighttime_policy_decides_whether_a_dark_array_delivers_vars() {
    let (mut idle, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let dark = darkened(&env);
    let (p_w, q_var) = step_at(&mut idle, &dark, 1.08, Duration::from_secs(60));
    approx_eq(p_w, 0.0);
    approx_eq(q_var, 0.0);

    let (mut statcom, env) = voltage_response_pv(
        Some(VoltVarSettings {
            q_at_night: Some(true),
            open_loop_response_time_s: Some(0.0),
            ..Default::default()
        }),
        None,
        None,
        5000.0,
        5000.0,
    );
    let dark = darkened(&env);
    let (p_w, q_var) = step_at(&mut statcom, &dark, 1.08, Duration::from_secs(60));
    approx_eq(p_w, 0.0);
    approx_eq(q_var, 0.44 * 5000.0);
    assert!(
        q_var > 0.0,
        "an over-voltage absorbs vars at zero active power"
    );
}

/// A release hands reactive control back to the curve, ramping from the
/// reactive power the inverter last delivered through the profile's
/// open-loop response time instead of jumping to the curve.
#[test]
fn a_release_returns_to_the_curve_from_the_delivered_reactive_power() {
    let (mut pv, env) =
        voltage_response_pv(Some(VoltVarSettings::default()), None, None, 5000.0, 5000.0);
    step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    approx_eq(pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap(), 0.0);

    // An external command far from the curve's request at 1.08 pu.
    pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 3000.0 })
        .unwrap();
    let (_p, delivered_var) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    approx_eq(delivered_var, 3000.0);

    pv.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();

    // One second against the 5 s response time closes part of the gap.
    let (_p, transferred_var) = step_at(&mut pv, &env, 1.08, Duration::from_secs(1));
    let target_var = 0.44 * 5000.0;
    assert!(
        transferred_var > target_var && transferred_var < delivered_var,
        "the transfer ramps from {delivered_var} toward {target_var}, got {transferred_var}"
    );
    let expected_var = delivered_var
        + (-libm::expm1(-std::f64::consts::LN_10 / 5.0)) * (target_var - delivered_var);
    approx_eq(transferred_var, expected_var);

    // A step long against the response time reaches the curve exactly.
    let (_p, settled_var) = step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    approx_eq(settled_var, target_var);
}

/// Volt-Watt remains active under an explicit power factor, and releasing
/// that authority transfers to Volt-VAR from the delivered reactive power.
#[test]
fn a_power_factor_release_preserves_volt_watt_and_ramps_into_volt_var() {
    let (mut pv, env) = voltage_response_pv(
        Some(VoltVarSettings::default()),
        Some(instant_volt_watt()),
        None,
        5000.0,
        5000.0,
    );
    step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    pv.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
        .unwrap();

    let (p_w, delivered_var) = step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    approx_eq(p_w, 2500.0);
    approx_eq(delivered_var, -1875.0);
    approx_eq(pv.telemetry().get(tk::Q_SOURCE).unwrap(), 2.0);
    approx_eq(pv.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);

    pv.apply_control(&ControlSignal::ReactiveModeRelease)
        .unwrap();
    let (p_w, transferred_var) = step_at(&mut pv, &env, 1.08, Duration::from_secs(1));
    let target_var = 0.44 * 5000.0;
    let expected_var = delivered_var
        + (-libm::expm1(-std::f64::consts::LN_10 / 5.0)) * (target_var - delivered_var);
    approx_eq(p_w, 2500.0);
    approx_eq(transferred_var, expected_var);
    approx_eq(pv.telemetry().get(tk::Q_SOURCE).unwrap(), 4.0);
    approx_eq(pv.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.5);
}

/// A tripped inverter delivers no active or reactive power even against a
/// curve that would request vars on the sag, and reports zero on both
/// response channels.
#[test]
fn a_tripped_voltage_response_delivers_no_active_or_reactive_power() {
    let (mut pv, env) = voltage_response_pv(
        Some(instant_volt_var()),
        Some(instant_volt_watt()),
        None,
        3000.0,
        3000.0,
    );
    step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    assert!(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap() > 0.0,
        "the online fixture starts with hardware clipping"
    );
    let (p_w, q_var) = step_at(&mut pv, &env, 0.6, Duration::from_secs(900));
    assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    approx_eq(p_w, 0.0);
    approx_eq(q_var, 0.0);
    approx_eq(pv.telemetry().get(tk::DC_POWER_KW).unwrap(), 0.0);
    approx_eq(pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(), 0.0);
    approx_eq(pv.telemetry().get(tk::DER1547_VV_Q_PU).unwrap(), 0.0);
    approx_eq(pv.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap(), 0.0);
}

/// Both internal response channels are declared on every PV, and a profile
/// with no voltage response publishes zero rather than leaving a stale
/// value behind.
#[test]
fn the_voltage_response_channels_are_declared_on_every_pv() {
    let mut pv = PV::new(config_single());
    let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let env = env_with_surfaces(
        vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 1_000.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }],
        25.0,
    );
    pv.init(&config_single(), &env).expect("PV initialises");
    step_at(&mut pv, &env, 1.0, Duration::from_secs(60));

    let names: Vec<&str> = pv
        .descriptor()
        .telemetry_fields
        .iter()
        .map(|field| field.name.as_ref())
        .collect();
    for channel in [tk::DER1547_VV_Q_PU, tk::DER1547_VW_LIMIT_PU] {
        assert!(names.contains(&channel), "{channel} is declared");
        assert_eq!(pv.telemetry().get(channel), Some(0.0), "{channel} is 0");
    }
}

// -- Live DER reconfiguration. --

/// A live update changes the apparent-power rating and the grid-code
/// profile atomically, and leaves the harvest and its soiling state alone.
#[test]
fn a_live_der_update_replaces_the_rating_and_profile() {
    let (mut pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    let capacity_w = pv.total_dc_capacity();
    let soiling = pv.harvest.soiling_state().cloned();

    let update = DerUpdate {
        inverter_capacity_va: Some(6000.0),
        der_1547: Some(Some(Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatIII),
            grid_code: None,
            overrides: None,
            volt_var: None,
            volt_watt: Some(instant_volt_watt()),
            priority: None,
        })),
    };
    assert!(pv.update_der(&update).expect("the update is valid"));
    assert_eq!(pv.inverter_capacity_va(), Some(6000.0));
    let resolved = pv.resolved_der().expect("the layer stays configured");
    assert!(
        resolved.volt_var.is_none(),
        "the new profile has no Volt-VAR"
    );
    assert!(
        resolved.volt_watt.is_some(),
        "the new profile sets Volt-Watt"
    );
    assert_eq!(pv.total_dc_capacity(), capacity_w);
    assert_eq!(pv.harvest.soiling_state().cloned(), soiling);

    // The replacement profile governs the next step: half the active
    // rating at 1.08 pu, with no Volt-VAR curve left to hold vars.
    let (p_w, q_var) = step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    approx_eq(p_w, 2500.0);
    approx_eq(q_var, 0.0);

    // Re-applying the same update asks for no change.
    assert!(!pv.update_der(&update).expect("a repeated update is valid"));
}

/// A rejected live update leaves the inverter exactly as it was.
#[test]
fn a_rejected_der_update_leaves_the_inverter_untouched() {
    let (mut pv, _env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1200.0 })
        .unwrap();
    let before = pv.save_state().expect("the state saves");

    let empty = pv
        .update_der(&DerUpdate::default())
        .expect_err("an empty update is rejected");
    assert!(empty.to_string().contains("must change"), "{empty}");

    let under_rated = pv
        .update_der(&DerUpdate {
            inverter_capacity_va: Some(4000.0),
            der_1547: None,
        })
        .expect_err("a VA rating below the active rating is rejected");
    assert!(
        under_rated.to_string().contains("inverter_capacity_va"),
        "{under_rated}"
    );

    let invalid_profile = pv
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(Some(Der1547Settings {
                grid_code: Some(crate::der1547::GridCode::En50549_1),
                category: None,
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

    assert_eq!(pv.save_state().expect("the state saves"), before);
    assert_eq!(pv.inverter_capacity_va(), Some(5000.0));
}

/// A live update may install the grid-code layer where the config carried
/// none, and remove it again, with the new controller driving the next
/// step each time.
#[test]
fn a_live_der_update_installs_and_removes_the_grid_code_layer() {
    let (mut pv, env) = make_inverter_pv(5000.0);
    assert!(pv.resolved_der().is_none());
    let (p_normal_w, _q) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    assert!(p_normal_w > 2500.0);

    pv.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(Some(Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatIII),
            grid_code: None,
            overrides: None,
            volt_var: None,
            volt_watt: Some(instant_volt_watt()),
            priority: None,
        })),
    })
    .expect("the live install is valid");
    assert!(pv.resolved_der().is_some(), "the layer is live");
    let (p_capped_w, _q) = step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    approx_eq(p_capped_w, 2500.0);

    pv.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(None),
    })
    .expect("the live removal is valid");
    assert!(pv.resolved_der().is_none(), "the layer is removed");
    let (p_free_w, _q) = step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    assert!(
        (p_free_w - p_normal_w).abs() < 1e-6,
        "a removed layer curtails nothing: {p_free_w} W vs {p_normal_w} W"
    );
}

/// Live profile cycling preserves the unconfigured watcher's excursion
/// edges: the same disturbance is never counted twice, and a disturbance
/// after an observed recovery is counted once.
#[test]
fn unconfigured_excursion_tracking_resumes_after_a_live_layer_cycle() {
    let (mut pv, env) = make_inverter_pv(5000.0);
    let settings = Der1547Settings::from_category(crate::der1547::Der1547Category::CatIII);
    let install = |pv: &mut PV| {
        pv.update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(Some(settings.clone())),
        })
        .expect("the live install is valid");
    };
    let remove = |pv: &mut PV| {
        pv.update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(None),
        })
        .expect("the live removal is valid");
    };
    let excursion_count = |pv: &PV| {
        pv.telemetry()
            .get(tk::DER1547_UNCONFIGURED_EXCURSIONS)
            .unwrap()
    };
    step_at(&mut pv, &env, 1.15, Duration::from_secs(60));
    approx_eq(excursion_count(&pv), 1.0);

    install(&mut pv);
    // A configured step inside the same disturbance does not create a
    // second unconfigured excursion when the layer is removed again. Use
    // a short step so the configured inverter has not tripped yet.
    step_at(&mut pv, &env, 1.15, Duration::from_secs(1));
    remove(&mut pv);
    step_at(&mut pv, &env, 1.15, Duration::from_secs(60));
    approx_eq(excursion_count(&pv), 1.0);

    install(&mut pv);
    step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    remove(&mut pv);
    step_at(&mut pv, &env, 1.15, Duration::from_secs(60));
    approx_eq(excursion_count(&pv), 2.0);

    // A configuration round trip with no configured step between does
    // not split the excursion already in progress into another event.
    install(&mut pv);
    remove(&mut pv);
    step_at(&mut pv, &env, 1.15, Duration::from_secs(60));
    approx_eq(excursion_count(&pv), 2.0);
}

/// The trip latch is a safety state: a live update cannot remove the layer
/// holding it.
#[test]
fn a_live_update_cannot_remove_the_grid_code_layer_while_tripped() {
    let (mut pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    step_at(&mut pv, &env, 0.6, Duration::from_secs(900));
    assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    let err = pv
        .update_der(&DerUpdate {
            inverter_capacity_va: None,
            der_1547: Some(None),
        })
        .expect_err("a tripped layer cannot be removed live");
    assert!(err.to_string().contains("tripped"), "{err}");
    assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert!(pv.resolved_der().is_some(), "the layer stays configured");
}

// -- Checkpointing the live DER state. --

/// A checkpoint restores the live apparent-power rating, the
/// inverter-priority pin, the reactive authority, and the whole grid-code
/// controller state (trip state and voltage-response filters).
#[test]
fn a_checkpoint_restores_the_live_der_state() {
    let (mut pv, env) =
        voltage_response_pv(Some(VoltVarSettings::default()), None, None, 5000.0, 5000.0);
    pv.apply_control(&ControlSignal::InverterPriorityMode {
        priority: InverterPriority::Cpf,
    })
    .unwrap();
    pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 2500.0 })
        .unwrap();
    step_at(&mut pv, &env, 1.05, Duration::from_secs(60));
    let state = pv.save_state().expect("the state saves");

    let (mut restored, _env) =
        voltage_response_pv(Some(VoltVarSettings::default()), None, None, 5000.0, 5000.0);
    restored.load_state(&state).expect("the state restores");

    assert_eq!(restored.inverter_capacity_va(), Some(5000.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);

    // The restored inverter resumes the live external command: the
    // commanded reactive power governs and reports its own source.
    let (_p_w, q_var) = step_at(&mut restored, &env, 1.05, Duration::from_secs(60));
    approx_eq(q_var, 2500.0);
    approx_eq(restored.telemetry().get(tk::Q_SOURCE).unwrap(), 1.0);

    // The inverter-priority pin rides the checkpoint too: an overload
    // now scales both components to the rating (Cpf).
    restored
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: 4000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    restored
        .apply_control(&ControlSignal::ReactiveSetpoint { var: 4000.0 })
        .unwrap();
    let (p_w, q_var) = step_at(&mut restored, &env, 1.05, Duration::from_secs(60));
    approx_eq(p_w, 5000.0 / 2.0_f64.sqrt());
    approx_eq(q_var, 5000.0 / 2.0_f64.sqrt());
}

/// Restoring over an inverter that already ran must publish the checkpoint's
/// controller state and reactive authority, not the target's previous step.
#[test]
fn a_checkpoint_replaces_the_previous_step_outcome() {
    let (mut source, env) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    source
        .apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    step_at(&mut source, &env, 1.0, Duration::from_secs(60));
    let state = source.save_state().expect("the online state saves");

    let (mut restored, _) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    step_at(&mut restored, &env, 0.6, Duration::from_secs(900));
    assert_eq!(restored.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    restored.load_state(&state).expect("the online state loads");
    assert_eq!(
        (
            restored.telemetry().get(tk::DER1547_TRIPPED),
            restored.telemetry().get(tk::Q_SOURCE),
        ),
        (Some(0.0), Some(1.0))
    );
    assert_eq!(restored.save_state().expect("the state saves"), state);
}

/// A between-step command does not rewrite the previous step's published
/// source. Restore must preserve that source over a stepped target, then let
/// the checkpoint's new authority govern the next step.
#[test]
fn a_checkpoint_preserves_the_last_published_source_across_an_authority_change() {
    let (mut source, env) = voltage_response_pv(None, None, None, 5000.0, 5000.0);
    step_at(&mut source, &env, 1.0, Duration::from_secs(60));
    assert_eq!(source.telemetry().get(tk::Q_SOURCE), Some(0.0));
    source
        .apply_control(&ControlSignal::ReactiveSetpoint { var: 1_000.0 })
        .unwrap();
    let state = source.save_state().expect("the external-Q state saves");

    let (mut restored, _) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    step_at(&mut restored, &env, 1.08, Duration::from_secs(60));
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(4.0));
    restored
        .load_state(&state)
        .expect("the external-Q state restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(0.0));
    assert_eq!(
        (
            restored.telemetry().get(tk::AC_POWER_KW),
            restored.telemetry().get(tk::DC_POWER_KW),
            restored.telemetry().get(tk::REACTIVE_POWER_KVAR),
            restored.telemetry().get(tk::CURTAILMENT_KW),
            restored.telemetry().get(tk::INVERTER_CLIPPING_KW),
        ),
        (Some(0.0), Some(0.0), Some(0.0), Some(0.0), Some(0.0)),
        "restore-instant zero flows must not retain the target's delivery or loss accounts"
    );
    assert_eq!(
        restored.update_control(&env),
        OperatingMode::Off,
        "the destination's prior generation must not survive into its restored control mode"
    );
    assert_eq!(restored.save_state().expect("the state saves"), state);

    step_at(&mut restored, &env, 1.0, Duration::from_secs(60));
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(1.0));
}

/// A live rating change and a live removal of the grid-code layer both ride
/// the checkpoint, so a restored inverter resumes the configuration it was
/// running rather than the one it was built with.
#[test]
fn a_checkpoint_restores_a_live_reconfiguration() {
    let (mut pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    pv.update_der(&DerUpdate {
        inverter_capacity_va: Some(6000.0),
        der_1547: Some(Some(Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatIII),
            grid_code: None,
            overrides: None,
            volt_var: Some(VoltVarSettings {
                q4_pu: Some(-0.30),
                open_loop_response_time_s: Some(0.0),
                ..Default::default()
            }),
            volt_watt: None,
            priority: None,
        })),
    })
    .expect("the rating and profile update is valid");
    let state = pv.save_state().expect("the state saves");

    let (mut restored, _env) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    restored.load_state(&state).expect("the state restores");
    assert_eq!(restored.inverter_capacity_va(), Some(6000.0));
    assert_eq!(restored.save_state().expect("the state saves"), state);
    // The restored curve and rating, not the config's original profile,
    // govern the next delivered reactive power.
    let (_p_w, q_var) = step_at(&mut restored, &env, 1.08, Duration::from_secs(60));
    approx_eq(q_var, 0.30 * 6000.0);

    pv.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(None),
    })
    .expect("the layer removal is valid");
    let removed = pv.save_state().expect("the state saves");
    restored.load_state(&removed).expect("the state restores");
    assert!(
        restored.resolved_der().is_none(),
        "the checkpoint's removal wins over the config's layer"
    );
}

/// A checkpoint the restoring equipment cannot run is refused before any
/// live field changes.
#[test]
fn a_checkpoint_the_equipment_cannot_run_is_refused_before_mutating() {
    let (pv, _env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let state = pv.save_state().expect("the state saves");

    // The restoring inverter's active rating exceeds the checkpoint's
    // apparent rating, so the checkpoint's VA circle cannot describe it.
    let (mut restored, _env) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 6000.0, 6000.0);
    restored
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1234.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    let before = restored.save_state().expect("the state saves");
    let err = restored
        .load_state(&state)
        .expect_err("a checkpoint below the active rating is refused");
    assert!(err.to_string().contains("inverter_capacity_va"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
}

/// A non-finite external setpoint is not a state the live signal API can
/// produce, so a checkpoint carrying one is rejected before any field
/// changes instead of poisoning the restored inverter's next step.
#[test]
fn a_checkpoint_rejects_a_nonfinite_external_setpoint_before_mutating() {
    let (source, _env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let state = source.save_state().expect("the valid state saves");
    let mut decoded: super::super::PvCheckpoint = crate::load_versioned(
        &state,
        PV::checkpoint_version(),
        "PV",
        source.descriptor().id,
    )
    .expect("the valid checkpoint decodes");
    decoded.reactive_mode = ReactiveControlMode::ExternalQ;
    decoded.q_setpoint_var = Some(f64::NAN);
    decoded.q_setpoint_source = 1;
    let malformed = crate::try_save_versioned(&decoded, PV::checkpoint_version(), "PV")
        .expect("the malformed fixture serializes");

    let (mut restored, _env) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let before = restored
        .save_state()
        .expect("the state before restore saves");
    let err = restored
        .load_state(&malformed)
        .expect_err("a non-finite external setpoint is rejected");
    assert!(err.to_string().contains("q_setpoint_var"), "{err}");
    assert_eq!(restored.save_state().expect("the state saves"), before);
}

/// The reactive mode, optional setpoint and source are one authority tuple:
/// an external mode needs a finite setpoint and a real external source,
/// while automatic and power-factor modes carry neither.
#[test]
fn a_checkpoint_rejects_an_inconsistent_reactive_authority_before_mutating() {
    let (source, _env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let state = source.save_state().expect("the valid state saves");
    let cases = [
        (ReactiveControlMode::ExternalQ, None, 1),
        (ReactiveControlMode::ExternalQ, Some(0.0), 0),
        (ReactiveControlMode::Automatic, None, 1),
        (ReactiveControlMode::PowerFactor, None, 1),
    ];
    for (mode, setpoint, source_code) in cases {
        let mut decoded: super::super::PvCheckpoint = crate::load_versioned(
            &state,
            PV::checkpoint_version(),
            "PV",
            source.descriptor().id,
        )
        .expect("the valid checkpoint decodes");
        decoded.reactive_mode = mode;
        decoded.q_setpoint_var = setpoint;
        decoded.q_setpoint_source = source_code;
        let malformed = crate::try_save_versioned(&decoded, PV::checkpoint_version(), "PV")
            .expect("the malformed fixture serializes");

        let (mut restored, _env) =
            voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
        let before = restored
            .save_state()
            .expect("the state before restore saves");
        let err = restored
            .load_state(&malformed)
            .expect_err("an inconsistent reactive authority is rejected");
        assert!(
            err.to_string().contains("reactive authority")
                || err.to_string().contains("commanded setpoint"),
            "{err}"
        );
        assert_eq!(restored.save_state().expect("the state saves"), before);
    }
}

/// Active-power controls restored from a checkpoint obey the same finite
/// ranges as the live signals, and a rejected payload changes nothing.
#[test]
fn a_checkpoint_rejects_nonfinite_active_power_controls_before_mutating() {
    let (source, _env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let state = source.save_state().expect("the valid state saves");
    for field in ["power_limit_w", "curtailment_fraction"] {
        let mut decoded: super::super::PvCheckpoint = crate::load_versioned(
            &state,
            PV::checkpoint_version(),
            "PV",
            source.descriptor().id,
        )
        .expect("the valid checkpoint decodes");
        if field == "power_limit_w" {
            decoded.power_limit_w = Some(f64::NAN);
        } else {
            decoded.curtailment_fraction = f64::NAN;
        }
        let malformed = crate::try_save_versioned(&decoded, PV::checkpoint_version(), "PV")
            .expect("the malformed fixture serializes");

        let (mut restored, _env) =
            voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
        let before = restored
            .save_state()
            .expect("the state before restore saves");
        let err = restored
            .load_state(&malformed)
            .expect_err("a non-finite active-power control is rejected");
        assert!(err.to_string().contains(field), "{field}: {err}");
        assert_eq!(restored.save_state().expect("the state saves"), before);
    }
}

/// Over-voltage Volt-Watt curtailment down to exactly zero active power must
/// not trip the nighttime gate on a sunlit PV inverter: Volt-VAR continues to
/// absorb reactive power at the Volt-Watt endpoint (`1.10 pu`), while a dark
/// array with `q_at_night = false` still produces zero vars.
#[test]
fn volt_var_absorbs_vars_when_volt_watt_curtails_sunlit_pv_to_zero() {
    let (mut pv, env) = voltage_response_pv(
        Some(VoltVarSettings::default()),
        Some(VoltWattSettings::default()),
        None,
        5000.0,
        5000.0,
    );

    // 1.09 pu over a 900 s step: Volt-Watt leaves 1250 W export, Volt-VAR
    // absorbs 0.44 pu (2200 var).
    let (p_109, q_109) = step_at(&mut pv, &env, 1.09, Duration::from_secs(900));
    approx_eq(p_109, 1250.0);
    approx_eq(q_109, 2200.0);

    // 1.10 pu over a 900 s step: Volt-Watt drives active export to exactly
    // zero, yet the sunlit inverter must still absorb 2200 var.
    let (p_110, q_110) = step_at(&mut pv, &env, 1.10, Duration::from_secs(900));
    assert_eq!(p_110, 0.0, "Volt-Watt curtails export to zero at V2");
    approx_eq(q_110, 2200.0);
    assert_eq!(pv.telemetry().get(tk::Q_SOURCE), Some(4.0));

    // At night (zero irradiance) with default `q_at_night = false`, Volt-VAR
    // returns zero reactive power.
    let mut dark = env;
    dark.weather.solar_irradiance[0].direct_w_m2 = 0.0;
    let (p_dark, q_dark) = step_at(&mut pv, &dark, 1.10, Duration::from_secs(900));
    assert_eq!(p_dark, 0.0);
    assert_eq!(q_dark, 0.0);
}

/// An out-of-vocabulary published reactive source code in a PV checkpoint is
/// rejected before any live field mutates.
#[test]
fn a_checkpoint_rejects_an_out_of_vocabulary_reactive_source_before_mutating() {
    let (source, _env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    let state = source.save_state().expect("the valid state saves");
    for bad_source in [-1.0, 5.0, 1.5, f64::NAN] {
        let mut decoded: super::super::PvCheckpoint = crate::load_versioned(
            &state,
            PV::checkpoint_version(),
            "PV",
            source.descriptor().id,
        )
        .expect("the valid checkpoint decodes");
        decoded.q_source = bad_source;
        let malformed = crate::try_save_versioned(&decoded, PV::checkpoint_version(), "PV")
            .expect("the malformed fixture serializes");

        let (mut restored, _env) =
            voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
        restored
            .apply_control(&ControlSignal::PowerLimit {
                max_power_w: 1234.0,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        let before = restored.save_state().expect("the state saves");
        let err = restored
            .load_state(&malformed)
            .expect_err("an out-of-vocabulary q_source is rejected");
        assert!(err.to_string().contains("reactive source"), "{err}");
        assert_eq!(restored.save_state().expect("the state saves"), before);
    }
}

/// Removing a PV's Volt-VAR curve via live `update_der` keeps the last step's
/// published `q_source` intact across an immediate checkpoint (PV does not
/// rewrite step telemetry between steps), and the next step publishes the new
/// profile's authority.
#[test]
fn a_live_profile_change_preserves_last_published_source_until_next_step() {
    let (mut pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    step_at(&mut pv, &env, 1.08, Duration::from_secs(60));
    assert_eq!(pv.telemetry().get(tk::Q_SOURCE), Some(4.0));

    pv.update_der(&DerUpdate {
        inverter_capacity_va: None,
        der_1547: Some(Some(Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatIII),
            grid_code: None,
            overrides: None,
            volt_var: None,
            volt_watt: Some(instant_volt_watt()),
            priority: None,
        })),
    })
    .expect("the profile replacement is valid");
    assert_eq!(
        pv.telemetry().get(tk::Q_SOURCE),
        Some(4.0),
        "a between-step update_der leaves PV's last published source intact"
    );
    let state = pv.save_state().expect("the post-update state saves");

    let (mut restored, _) =
        voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    restored
        .load_state(&state)
        .expect("the post-update checkpoint restores");
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(4.0));
    assert!(restored.resolved_der().unwrap().volt_var.is_none());

    let (_p, q_var) = step_at(&mut restored, &env, 1.08, Duration::from_secs(60));
    assert_eq!(restored.telemetry().get(tk::Q_SOURCE), Some(0.0));
    approx_eq(q_var, 0.0);
}

/// When the VA circle trades active power down below the active hardware rating
/// under Var priority, the array backs off its DC operating point and must not
/// publish stale pre-circle DC/AC hardware clipping.
#[test]
fn pv_circle_tradeoff_does_not_book_stale_hardware_clipping() {
    let (mut pv, env) = voltage_response_pv(Some(instant_volt_var()), None, None, 5000.0, 5000.0);
    pv.apply_control(&ControlSignal::InverterPriorityMode {
        priority: InverterPriority::Var,
    })
    .unwrap();
    pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 4_800.0 })
        .unwrap();
    let (p_w, q_var) = step_at(&mut pv, &env, 1.0, Duration::from_secs(60));
    let dc_w = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
    let clip_w = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
    assert!(
        p_w < 5_000.0,
        "the circle trades active power down to {p_w} W"
    );
    approx_eq(q_var, 4_800.0);
    approx_eq(dc_w, p_w);
    assert_eq!(
        clip_w, 0.0,
        "with extraction below the active rating no hardware clipping remains, got {clip_w}"
    );
}
