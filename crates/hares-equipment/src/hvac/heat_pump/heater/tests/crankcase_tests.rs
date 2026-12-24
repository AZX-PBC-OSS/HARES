//! Behavioral tests for heat-pump heater crankcase ownership, physics, and
//! the companion compressor interlock seam.

use super::*;
use crate::EquipmentRegistry;
use hares_types::{EndUse, telemetry_keys as tk};

fn thermal_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    }
}

fn crankcase_config(
    crankcase_heater_w: Option<f64>,
    crankcase_heater_threshold_c: Option<f64>,
    backup_capacity_w: f64,
    fan_power_w: f64,
) -> EquipmentConfig {
    heater_config_with(|typed| {
        typed.crankcase_heater_w = crankcase_heater_w;
        typed.crankcase_heater_threshold_c = crankcase_heater_threshold_c;
        typed.common.backup_capacity_w = Some(backup_capacity_w);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(fan_power_w);
    })
}

fn step_once(eq: &mut impl Equipment, environment: &EnvironmentState) -> PortSlots {
    let mut ports = thermal_ports();
    eq.update_control(environment);
    eq.step(environment, Duration::from_secs(60), &mut ports)
        .unwrap();
    ports
}

#[test]
fn ashp_default_crankcase_draws_on_heating_end_use_below_threshold() {
    let cfg = crankcase_config(None, None, 0.0, 0.0);
    let environment = env(23.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    let ports = step_once(&mut eq, &environment);

    assert_eq!(eq.descriptor().end_use, EndUse::HVAC_HEATING);
    assert_eq!(eq.crankcase_threshold_c(), Some(10.0));
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(50.0));
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(50.0));
    assert_eq!(eq.telemetry().get(tk::MAIN_POWER_KW), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::COP), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::COMPRESSOR_KW), Some(0.0));
    assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);

    // At and above the 10 C threshold the heater is off.
    let warm = env(23.0, 10.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &warm).unwrap();
    step_once(&mut eq, &warm);
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(0.0));
}

#[test]
fn crankcase_capacity_curve_config_scales_rated_draw() {
    let cfg = heater_config_with(|typed| {
        typed.crankcase_heater_w = Some(100.0);
        typed.crankcase_heater_threshold_c = Some(10.0);
        typed.crankcase_capacity_curve_coeffs = Some([1.0, 0.1, 0.0]);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
    });
    let environment = env(23.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    step_once(&mut eq, &environment);

    assert_eq!(
        eq.telemetry().get(tk::CRANKCASE_KW),
        Some(150.0),
        "the configured curve must scale 100 W by 1.5 at 5 C"
    );
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(150.0));
}

#[test]
fn mshp_default_crankcase_draws_fifteen_watts_below_zero_threshold() {
    let cfg = mshp_config_with(|typed| {
        typed.crankcase_heater_w = None;
        typed.crankcase_heater_threshold_c = None;
    });
    let cold = env(23.0, -5.0, 0.003);
    let mut eq = MinisplitHeater::new(cfg.clone());
    eq.init(&cfg, &cold).unwrap();
    step_once(&mut eq, &cold);

    assert_eq!(eq.descriptor().end_use, EndUse::HVAC_HEATING);
    assert_eq!(eq.crankcase_threshold_c(), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(15.0));

    // Above the 0 C MSHP threshold the crankcase heater is off.
    let cool = env(23.0, 5.0, 0.003);
    let mut eq = MinisplitHeater::new(cfg.clone());
    eq.init(&cfg, &cool).unwrap();
    step_once(&mut eq, &cool);
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(0.0));
}

#[test]
fn crankcase_draw_is_excluded_from_cop_and_main_power() {
    let cfg = crankcase_config(None, None, 0.0, 0.0);
    let environment = env(18.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::DutyCycle {
        on_fraction: 0.5,
        period_s: None,
        component: None,
    })
    .unwrap();
    step_once(&mut eq, &environment);

    let crankcase_w = eq.telemetry().get(tk::CRANKCASE_KW).unwrap();
    let compressor_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap();
    let electric_w = eq.telemetry().get(tk::ELECTRIC_KW).unwrap();
    let main_power_w = eq.telemetry().get(tk::MAIN_POWER_KW).unwrap();
    let cop = eq.telemetry().get(tk::COP).unwrap();

    assert!(
        (crankcase_w - 25.0).abs() < 1e-9,
        "half compressor runtime must leave half rated crankcase draw; got {crankcase_w}"
    );
    assert!(compressor_w > 0.0);
    assert!(
        (main_power_w - compressor_w).abs() < 1e-9,
        "MAIN_POWER_KW must remain compressor-only: main={main_power_w}, compressor={compressor_w}"
    );
    assert!(
        (electric_w - (compressor_w + fan_w + crankcase_w)).abs() < 1e-6,
        "electric total must include the crankcase draw: electric={electric_w}, parts={}",
        compressor_w + fan_w + crankcase_w
    );
    let hp_gross_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap() + fan_w;
    let expected_cop = hp_gross_w / compressor_w;
    assert!(
        (cop - expected_cop).abs() < 1e-9,
        "COP must divide compressor-only input: cop={cop}, expected={expected_cop}"
    );
}

#[test]
fn er_only_operation_leaves_compressor_off_and_draws_full_crankcase() {
    let cfg = crankcase_config(None, None, 4_000.0, 0.0);
    let environment = env(18.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingER,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    step_once(&mut eq, &environment);

    assert_eq!(
        eq.telemetry().get(tk::OPERATING_MODE),
        Some(OperatingMode::HeatingER.as_code())
    );
    assert_eq!(eq.telemetry().get(tk::COMPRESSOR_KW), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(50.0));
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(4_050.0));
}

#[test]
fn crankcase_scales_with_post_duty_dr_and_power_limit_compressor_rtf() {
    fn run(duty_cycle: Option<f64>, dr_level: Option<DRLevel>, power_limit_w: Option<f64>) -> f64 {
        let cfg = crankcase_config(None, None, 0.0, 0.0);
        let environment = env(18.0, 5.0, 0.003);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHP,
        })
        .unwrap();
        if let Some(on_fraction) = duty_cycle {
            eq.apply_control(&ControlSignal::DutyCycle {
                on_fraction,
                period_s: None,
                component: None,
            })
            .unwrap();
        }
        if let Some(level) = dr_level {
            eq.apply_control(&ControlSignal::DemandResponse {
                level,
                duration_s: None,
            })
            .unwrap();
        }
        if let Some(max_power_w) = power_limit_w {
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        }
        step_once(&mut eq, &environment);
        eq.telemetry().get(tk::CRANKCASE_KW).unwrap()
    }

    let full = run(None, None, None);
    assert!(
        full.abs() < 1e-9,
        "full compressor runtime leaves no crankcase draw; got {full}"
    );

    let half_duty = run(Some(0.5), None, None);
    assert!(
        (half_duty - 25.0).abs() < 1e-9,
        "half duty must leave half crankcase; got {half_duty}"
    );

    let dr_high = run(None, Some(DRLevel::High), None);
    assert!(
        (dr_high - 10.0).abs() < 1e-9,
        "DR High's 0.8 load factor must leave 10 W crankcase; got {dr_high}"
    );

    // The identity-curve compressor draws 8000 W * 0.33 = 2640 W at full
    // runtime; a 1320 W cap halves its delivered RTF.
    let capped = run(None, None, Some(1_320.0));
    assert!(
        (capped - 25.0).abs() < 1e-9,
        "half post-limit RTF must leave 25 W crankcase; got {capped}"
    );

    let duty_and_cap = run(Some(0.5), None, Some(660.0));
    assert!(
        (duty_and_cap - 37.5).abs() < 1e-9,
        "quarter post-limit duty must leave 37.5 W crankcase; got {duty_and_cap}"
    );
}

#[test]
fn crankcase_voltage_response_is_resistive_with_zero_reactive_and_heat() {
    let cfg = crankcase_config(None, None, 0.0, 0.0);
    let mut environment = env(23.0, 5.0, 0.003);
    environment.grid.voltage_pu = 0.8;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    let ports = step_once(&mut eq, &environment);

    let expected_w = 50.0 * 0.8 * 0.8;
    assert!(
        (eq.telemetry().get(tk::CRANKCASE_KW).unwrap() - expected_w).abs() < 1e-9,
        "resistive crankcase draw must follow (V/V0)^2"
    );
    assert_eq!(eq.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::THERMAL_OUTPUT_W), Some(0.0));
    assert_eq!(
        eq.nominal_electric_draw_w(),
        Some(50.0),
        "the premise base must retain the crankcase heater's reference-voltage draw"
    );
    assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
}

#[test]
fn crankcase_respects_bus_energization_availability_and_unscaled_share() {
    let cfg = crankcase_config(None, None, 0.0, 0.0);

    let mut dead = env(23.0, 5.0, 0.003);
    dead.grid.voltage_pu = 0.0;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &dead).unwrap();
    step_once(&mut eq, &dead);
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(0.0));

    let mut partial = env(23.0, 5.0, 0.003);
    partial.grid.voltage_pu = 0.0;
    partial.grid.island_bus_voltage_pu = Some(1.0);
    partial.grid.main_energized_fraction = 0.5;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &partial).unwrap();
    let ports = step_once(&mut eq, &partial);
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(25.0));
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(25.0));
    assert_eq!(ports.electrical.switchover_unserved_w, 25.0);

    // A fractional load share does not scale the served standby base.
    let cfg_half = heater_config_with(|typed| {
        typed.crankcase_heater_w = None;
        typed.crankcase_heater_threshold_c = None;
        typed.common.fraction_heating_load_served = Some(0.5);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
    });
    let shared = env(23.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg_half.clone());
    eq.init(&cfg_half, &shared).unwrap();
    step_once(&mut eq, &shared);
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(50.0));
}

#[test]
fn companion_compressor_rtf_suppresses_crankcase_and_clears_per_step() {
    let cfg = crankcase_config(None, None, 0.0, 0.0);
    let environment = env(23.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();

    eq.set_companion_compressor_rtf(0.6);
    step_once(&mut eq, &environment);
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(20.0));

    step_once(&mut eq, &environment);
    assert_eq!(
        eq.telemetry().get(tk::CRANKCASE_KW),
        Some(50.0),
        "the companion RTF is transient and must clear after one step"
    );
}

#[test]
fn load_state_resets_transient_crankcase_and_companion_state() {
    let cfg = crankcase_config(None, None, 0.0, 0.0);
    let environment = env(23.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    step_once(&mut eq, &environment);
    let checkpoint = eq.save_state().unwrap();

    let mut restored = ASHPHeater::new(cfg.clone());
    restored.init(&cfg, &environment).unwrap();
    restored.set_companion_compressor_rtf(0.9);
    restored.load_state(&checkpoint).unwrap();
    assert_eq!(restored.telemetry().get(tk::CRANKCASE_KW), Some(0.0));

    step_once(&mut restored, &environment);
    assert_eq!(
        restored.telemetry().get(tk::CRANKCASE_KW),
        Some(50.0),
        "restore must not retain companion suppression from before the checkpoint"
    );
}

#[test]
fn compressor_pair_hooks_forward_through_the_registry_wrapper() {
    let registry = EquipmentRegistry::new();
    let cfg = heater_config_with(|typed| {
        typed.common.compressor_pair_id = Some("hp-pair-1".to_string());
        typed.crankcase_heater_w = Some(50.0);
        typed.crankcase_heater_threshold_c = Some(10.0);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
    });
    let environment = env(23.0, 5.0, 0.003);
    let mut eq = registry
        .create("ASHP Heater", cfg.clone())
        .expect("ASHP Heater is registered");
    eq.init(&cfg, &environment).unwrap();
    assert_eq!(eq.compressor_pair_id(), Some("hp-pair-1"));
    assert_eq!(eq.crankcase_threshold_c(), Some(10.0));

    eq.set_companion_compressor_rtf(0.6);
    let mut ports = thermal_ports();
    eq.update_control(&environment);
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(20.0));

    let mshp_cfg = mshp_config_with(|typed| {
        typed.common.compressor_pair_id = Some("mshp-pair-1".to_string());
        typed.crankcase_heater_w = Some(15.0);
        typed.crankcase_heater_threshold_c = Some(0.0);
    });
    let mut mshp = registry
        .create("MSHP Heater", mshp_cfg.clone())
        .expect("MSHP Heater is registered");
    mshp.init(&mshp_cfg, &environment).unwrap();
    assert_eq!(mshp.compressor_pair_id(), Some("mshp-pair-1"));
    assert_eq!(mshp.crankcase_threshold_c(), Some(0.0));

    let disabled = heater_config_with(|typed| {
        typed.crankcase_heater_w = Some(0.0);
    });
    let mut eq = registry
        .create("ASHP Heater", disabled.clone())
        .expect("ASHP Heater is registered");
    eq.init(&disabled, &environment).unwrap();
    assert_eq!(eq.crankcase_threshold_c(), None);
}

#[test]
fn ground_and_water_source_heaters_reject_explicit_crankcase_heater() {
    type HeaterFactory = fn(EquipmentConfig) -> Box<dyn Equipment>;
    let cases: [(&str, HeaterFactory); 2] = [
        ("GSHP Heater", |cfg| Box::new(GshpHeater::new(cfg))),
        ("WSHP Heater", |cfg| Box::new(WshpHeater::new(cfg))),
    ];
    for (class, build) in cases {
        let mut typed = gshp_typed_config();
        typed.crankcase_heater_w = Some(50.0);
        let cfg = EquipmentConfig::from_typed(class.to_string(), class.to_string(), typed)
            .expect("typed config builds");
        let environment = env(18.0, 5.0, 0.003);
        let mut eq = build(cfg.clone());
        let err = eq
            .init(&cfg, &environment)
            .expect_err("explicit positive crankcase draw must fail closed");
        assert!(
            err.to_string().contains("crankcase_heater_w"),
            "{class}: error must name crankcase_heater_w, got: {err}"
        );
    }

    let typed = gshp_typed_config();
    let cfg =
        EquipmentConfig::from_typed("GSHP Heater".to_string(), "GSHP Heater".to_string(), typed)
            .unwrap();
    let environment = env(18.0, 5.0, 0.003);
    let mut eq = GshpHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    step_once(&mut eq, &environment);
    assert_eq!(eq.crankcase_threshold_c(), None);
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(0.0));
}

#[test]
fn ashp_heater_with_is_mini_split_uses_minisplit_crankcase_defaults() {
    let cfg = heater_config_with(|typed| {
        typed.common.is_mini_split = true;
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
        typed.crankcase_heater_w = None;
        typed.crankcase_heater_threshold_c = None;
    });

    // At 5 C OAT (above the 0 C mini-split threshold, below the 10 C ASHP
    // threshold), a flagged mini-split ASHP wrapper must draw 0 W.
    let mild = env(23.0, 5.0, 0.003);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &mild).unwrap();
    assert_eq!(
        eq.crankcase_threshold_c(),
        Some(0.0),
        "ASHP wrapper with is_mini_split=true must default to the 0 C mini-split threshold"
    );
    step_once(&mut eq, &mild);
    assert_eq!(
        eq.telemetry().get(tk::CRANKCASE_KW),
        Some(0.0),
        "ASHP wrapper with is_mini_split=true must not energize crankcase at 5 C OAT"
    );

    // Below 0 C OAT, it must draw the 15 W mini-split default, not 50 W.
    let cold = env(23.0, -5.0, 0.001);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &cold).unwrap();
    step_once(&mut eq, &cold);
    assert_eq!(
        eq.telemetry().get(tk::CRANKCASE_KW),
        Some(15.0),
        "ASHP wrapper with is_mini_split=true must default to the 15 W mini-split rating"
    );
}
