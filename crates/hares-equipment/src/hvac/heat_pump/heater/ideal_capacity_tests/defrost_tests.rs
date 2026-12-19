//! Behavioral tests for variable-speed ideal defrost power, continuous
//! resistive-defrost telemetry & checkpoint duty-cycle write-back, and
//! external capacity-limit delivery predicates.

use super::*;
use crate::hvac::heat_pump::defrost::{DefrostControl, DefrostStrategy};
use crate::hvac::heat_pump::heater::defrost_availability::HpCurveSelection;

/// Variable-speed defrost power uses the pre-defrost request and selected
/// operating point even when the post-defrost ceiling clips delivered heat.
#[test]
fn variable_speed_ideal_defrost_power_uses_pre_defrost_capacity() {
    let cfg = variable_speed_heating_config_with(|typed| {
        typed.common.fan_power_w = Some(0.0);
    });
    let env = {
        let mut e = make_env(18.0, 900);
        e.weather.outdoor_temp_c = 0.0;
        e
    };
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 25_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .unwrap();

    let tel = eq.telemetry();
    let tf = tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0);
    assert!(tf > 0.0, "the fixture must activate defrost");
    assert!(
        tel.get(tk::HP_CAPACITY_W).unwrap_or(0.0) < 25_000.0,
        "the post-defrost ceiling must clip the 25 kW request"
    );
    let eir_ratio = tel.get(tk::EIR_RATIO).unwrap_or(0.0);
    let extra_w = tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0);
    let expected_w = 25_000.0 * 0.33 * eir_ratio * (0.954 * (1.0 - tf)) + extra_w;
    let electric_w = ideal_electric_w(&eq);
    assert!(
        (electric_w - expected_w).abs() < 1e-6,
        "variable-speed draw must use pre-defrost capacity: \
         got {electric_w:.6} W, expected {expected_w:.6} W"
    );
}

/// The variable-speed ideal path closes a continuous resistive-defrost
/// request exactly instead of stacking the element's zone heat on top of
/// the full request, writes back the solved `duty_cycle` so `DUTY_CYCLE`,
/// `PART_LOAD_RATIO`, `PART_LOAD_FACTOR`, and `RUNTIME_FRACTION` stay
/// self-consistent, and preserves that solved duty across checkpoint save/load.
#[test]
fn variable_speed_ideal_continuous_resistive_defrost_closes_the_request() {
    for control in [DefrostControl::Timed, DefrostControl::OnDemand] {
        let cfg = variable_speed_heating_config_with(|typed| {
            typed.common.fan_power_w = Some(0.0);
            typed.defrost.control = control;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.5;
        });
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 0.0;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::HeatingHP,
            "{control:?}: the coil plus element must cover the request without a backup call"
        );
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let tel = eq.telemetry();
        assert!(
            tel.get(tk::DEFROST_Q_W).unwrap_or(0.0) < 0.0,
            "{control:?}: the fixture must activate continuous resistive defrost: defrost_q={} W",
            tel.get(tk::DEFROST_Q_W).unwrap_or(0.0)
        );
        let delivered_w =
            tel.get(tk::HP_CAPACITY_W).unwrap_or(0.0) + tel.get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (delivered_w - 4_000.0).abs() < 1e-6,
            "{control:?}: coil plus element must close the request: delivered={delivered_w:.6} W, \
             expected=4000.000000 W"
        );

        // Verify the solved duty cycle was written back so telemetry and
        // checkpoints agree on one consistent (PLR, PLF, RTF) operating point.
        let duty = tel.get(tk::DUTY_CYCLE).unwrap();
        let plr = tel.get(tk::PART_LOAD_RATIO).unwrap();
        let plf = tel.get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = tel.get(tk::RUNTIME_FRACTION).unwrap();
        let tf = tel.get(tk::DEFROST_TIME_FRACTION).unwrap();
        let extra_w = tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap();
        let speed_index = eq.core.hvac.runtime.last_speed_index;
        let expected_plf = eq.core.hvac.part_load_factor_at(plr, speed_index);
        let expected_rtf = (plr / plf).clamp(0.0, 1.0);
        assert_eq!(
            duty, plr,
            "{control:?}: DUTY_CYCLE must match PART_LOAD_RATIO"
        );
        assert!(
            (plf - expected_plf).abs() < 1e-12,
            "{control:?}: PART_LOAD_FACTOR ({plf}) must match PLF(PLR) ({expected_plf})"
        );
        assert!(
            (rtf - expected_rtf).abs() < 1e-12,
            "{control:?}: RUNTIME_FRACTION ({rtf}) must equal PLR/PLF ({expected_rtf})"
        );
        assert!(
            (extra_w - 1_000.0 * tf * rtf).abs() < 1e-6,
            "{control:?}: defrost extra power ({extra_w:.6} W) must match 1000 * tf * rtf ({:.6} W)",
            1_000.0 * tf * rtf
        );

        let blob = eq.save_state().expect("checkpoint saves");
        let mut restored = ASHPHeater::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored.load_state(&blob).expect("checkpoint restores");
        assert_eq!(
            restored.core.hvac.runtime.duty_cycle, plr,
            "{control:?}: checkpoint restore must carry the solved duty_cycle"
        );
    }
}

/// A zero post-defrost coil ceiling must not leave the variable-speed
/// element sized from a phantom compressor request, and must publish the
/// solved duty cycle across telemetry and checkpoint state.
#[test]
fn variable_speed_ideal_continuous_resistive_defrost_zero_coil_closes_request() {
    for control in [DefrostControl::Timed, DefrostControl::OnDemand] {
        let cfg = variable_speed_heating_config_with(|typed| {
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
            typed.defrost.control = control;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.capacity_reduction_factor = 0.0;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.5;
        });
        let env = {
            let mut e = make_env(18.0, 900);
            e.weather.outdoor_temp_c = 0.0;
            e.weather.outdoor_humidity_ratio = 0.004;
            e
        };
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 10.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .unwrap();

        let tel = eq.telemetry();
        assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(0.0));
        let element_heat_w = tel.get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (element_heat_w - 10.0).abs() < 1e-6,
            "{control:?}: the variable-speed element alone must close the attainable request: \
             delivered={element_heat_w:.6} W, expected=10.000000 W"
        );
        let duty = tel.get(tk::DUTY_CYCLE).unwrap();
        let plr = tel.get(tk::PART_LOAD_RATIO).unwrap();
        let plf = tel.get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = tel.get(tk::RUNTIME_FRACTION).unwrap();
        let tf = tel.get(tk::DEFROST_TIME_FRACTION).unwrap();
        assert_eq!(duty, plr, "{control:?}: DUTY_CYCLE must match solved PLR");
        assert!(
            (rtf - (plr / plf).clamp(0.0, 1.0)).abs() < 1e-12,
            "{control:?}: RTF must match solved PLR/PLF"
        );
        assert!(
            (element_heat_w - 1_000.0 * tf * rtf * 0.5).abs() < 1e-6,
            "{control:?}: published RTF must reconcile the delivered element heat"
        );
    }
}

/// Variable-speed preview and commit share the selected curve bracket and
/// pre-defrost power basis in both active and inactive defrost weather.
#[test]
fn variable_speed_preview_motor_power_matches_commit() {
    for control in [
        DefrostControl::Timed,
        DefrostControl::OnDemand,
        DefrostControl::Disabled,
    ] {
        for strategy in [DefrostStrategy::ReverseCycle, DefrostStrategy::Resistive] {
            for outdoor_c in [-5.0, 8.0] {
                let cfg = variable_speed_heating_config_with(|typed| {
                    typed.common.fan_power_w = Some(0.0);
                    typed.defrost.control = control;
                    typed.defrost.strategy = strategy;
                    typed.defrost.defrost_discrete_cycle = false;
                    if strategy == DefrostStrategy::Resistive {
                        typed.defrost.resistive_defrost_capacity_w = 1_000.0;
                        typed.defrost.resistive_defrost_zone_fraction = 0.5;
                    }
                });
                let mut env = make_env(18.0, 900);
                env.weather.outdoor_temp_c = outdoor_c;
                env.weather.outdoor_humidity_ratio = 0.004;
                let mut eq = ASHPHeater::new(cfg.clone());
                eq.init(&cfg, &env).unwrap();
                let request_w = 4_000.0;
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: request_w,
                    degraded: false,
                })
                .unwrap();
                eq.update_control(&env);

                let zone_temp_c = env.zones[0].temperature_c;
                let gross_request_w = eq.core.hvac.pre_dse_capacity_w(request_w);
                let source_temp_c = eq.core.source_temp.compute(&env);
                let (selection, ceiling_w) = eq.core.hvac.curve_corrected_selection(
                    true,
                    gross_request_w,
                    zone_temp_c,
                    source_temp_c,
                    1.0,
                );
                let point = eq.core.hp_available_operating_point(
                    &env,
                    HpCurveSelection {
                        curve_capacity_w: ceiling_w,
                        stage_capacity_w: eq
                            .core
                            .stage_nominal_capacity_w(selection.speed_index, selection.speed_frac),
                        speed_index: selection.speed_index,
                        speed_frac: selection.speed_frac,
                        zone_temp_c,
                        selected_plr: Some(selection.part_load_ratio),
                        discrete_ideal_bracket: false,
                    },
                    Some(gross_request_w),
                );
                let preview_w = eq.core.step_defrost_delivery(&point).motor_electric_w;

                eq.step(&env, Duration::from_secs(900), &mut make_ports())
                    .unwrap();
                let committed_w = eq
                    .core_output()
                    .performance
                    .main_power_w
                    .expect("the running compressor publishes its power");
                assert!(committed_w > 0.0);
                assert_eq!(
                    preview_w.to_bits(),
                    committed_w.to_bits(),
                    "{control:?}/{strategy:?}/OAT={outdoor_c}: preview {preview_w:.9} W \
                     must match committed {committed_w:.9} W bit-for-bit"
                );
            }
        }
    }
}

/// The delivery predicate applies the external capacity fraction once. A
/// request inside the real ceiling must not invent backup delivery when
/// the compressor's transient load is zero.
#[test]
fn variable_speed_delivery_applies_the_capacity_limit_once() {
    let cfg = variable_speed_heating_config_with(|typed| {
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.fan_power_w = Some(0.0);
        typed.er_lockout_temp_c = Some(100.0);
    });
    let env = make_env(18.0, 900);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
        .unwrap();
    eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
        .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 10_000.0,
        degraded: false,
    })
    .unwrap();

    assert!(!eq.preview_hvac_call(&env));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 10_000.0));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .unwrap();
    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
}
