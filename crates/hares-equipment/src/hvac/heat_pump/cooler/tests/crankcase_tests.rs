//! Behavioral tests for heat-pump cooler crankcase defaults, overrides, and hooks.

use super::*;

fn cooler_crankcase_config(
    equipment_type: &str,
    crankcase_heater_w: Option<f64>,
    crankcase_heater_threshold_c: Option<f64>,
    compressor_pair_id: Option<&str>,
) -> EquipmentConfig {
    let base = if equipment_type == "MSHP Cooler" {
        typed_config(
            serde_json::json!({
                "zone_id": 1,
                "cooling_capacity_w": 8_000.0,
                "cooling_eir": 0.33,
                "number_of_speeds": 1,
                "is_mini_split": true,
                "fan_power_w": 0.0
            }),
            equipment_type,
        )
    } else {
        let mut typed = base_config()
            .typed::<crate::HeatPumpCoolerConfig>()
            .expect("base cooler config");
        typed.common.fan_power_w = Some(0.0);
        EquipmentConfig::from_typed("HP Cooler".to_string(), equipment_type.to_string(), typed)
            .expect("cooler config builds")
    };
    let mut typed = base
        .typed::<crate::HeatPumpCoolerConfig>()
        .expect("typed cooler config");
    typed.crankcase_heater_w = crankcase_heater_w;
    typed.crankcase_heater_threshold_c = crankcase_heater_threshold_c;
    typed.common.compressor_pair_id = compressor_pair_id.map(str::to_string);
    EquipmentConfig::from_typed("HP Cooler".to_string(), equipment_type.to_string(), typed)
        .expect("cooler config builds")
}

fn cooler_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![hares_types::HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    }
}

fn step_cooler(eq: &mut impl Equipment, environment: &EnvironmentState) -> PortSlots {
    let mut ports = cooler_ports();
    eq.update_control(environment);
    eq.step(environment, Duration::from_secs(60), &mut ports)
        .unwrap();
    ports
}

#[test]
fn direct_cooler_configs_default_to_zero_crankcase_without_clobbering_overrides() {
    for (equipment_type, constructor) in [
        (
            "ASHP Cooler",
            HpCooler::ashp_cooler as fn(EquipmentConfig) -> HpCooler,
        ),
        (
            "MSHP Cooler",
            HpCooler::mshp_cooler as fn(EquipmentConfig) -> HpCooler,
        ),
    ] {
        let cold = cooling_env(21.0, -5.0);
        let default_cfg = cooler_crankcase_config(equipment_type, None, None, None);
        let mut eq = constructor(default_cfg.clone());
        eq.init(&default_cfg, &cold).unwrap();
        let ports = step_cooler(&mut eq, &cold);
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "{equipment_type}: a direct cooler config defaults to 0 W crankcase"
        );
        assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(0.0));

        let override_cfg = cooler_crankcase_config(equipment_type, Some(50.0), Some(10.0), None);
        let mut eq = constructor(override_cfg.clone());
        eq.init(&override_cfg, &cold).unwrap();
        let ports = step_cooler(&mut eq, &cold);
        assert_eq!(
            ports.electrical.net_active_w(),
            50.0,
            "{equipment_type}: explicit crankcase watts must not be clobbered"
        );
        assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(50.0));
    }
}

#[test]
fn cooler_crankcase_capacity_curve_config_scales_rated_draw() {
    let base = cooler_crankcase_config("ASHP Cooler", Some(100.0), Some(10.0), None);
    let mut typed = base
        .typed::<crate::HeatPumpCoolerConfig>()
        .expect("typed cooler config");
    typed.crankcase_capacity_curve_coeffs = Some([1.0, 0.1, 0.0]);
    let cfg =
        EquipmentConfig::from_typed("HP Cooler".to_string(), "ASHP Cooler".to_string(), typed)
            .expect("cooler config builds");
    let environment = cooling_env(21.0, 5.0);
    let mut eq = HpCooler::ashp_cooler(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    let ports = step_cooler(&mut eq, &environment);

    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(150.0));
    assert_eq!(ports.electrical.net_active_w(), 150.0);
}

#[test]
fn cooling_only_ashp_and_mshp_honor_explicit_crankcase_watts() {
    let ashp_cfg = cooler_crankcase_config("ASHP Cooler", Some(50.0), Some(10.0), None);
    let ashp_env = cooling_env(21.0, 5.0);
    let mut ashp = HpCooler::ashp_cooler(ashp_cfg.clone());
    ashp.init(&ashp_cfg, &ashp_env).unwrap();
    step_cooler(&mut ashp, &ashp_env);
    assert_eq!(ashp.descriptor().end_use, EndUse::HVAC_COOLING);
    assert_eq!(ashp.telemetry().get(tk::CRANKCASE_KW), Some(50.0));
    assert_eq!(ashp.telemetry().get(tk::ELECTRIC_KW), Some(50.0));

    let mshp_cfg = cooler_crankcase_config("MSHP Cooler", Some(15.0), Some(0.0), None);
    let mshp_cold = cooling_env(21.0, -5.0);
    let mut mshp = HpCooler::mshp_cooler(mshp_cfg.clone());
    mshp.init(&mshp_cfg, &mshp_cold).unwrap();
    step_cooler(&mut mshp, &mshp_cold);
    assert_eq!(mshp.descriptor().end_use, EndUse::HVAC_COOLING);
    assert_eq!(mshp.telemetry().get(tk::CRANKCASE_KW), Some(15.0));

    let mshp_warm = cooling_env(21.0, 5.0);
    let mut mshp = HpCooler::mshp_cooler(mshp_cfg.clone());
    mshp.init(&mshp_cfg, &mshp_warm).unwrap();
    step_cooler(&mut mshp, &mshp_warm);
    assert_eq!(mshp.telemetry().get(tk::CRANKCASE_KW), Some(0.0));
}

#[test]
fn gshp_and_wshp_coolers_reject_explicit_crankcase_heater() {
    type CoolerFactory = fn(EquipmentConfig) -> Box<dyn Equipment>;
    let cases: [(&str, CoolerFactory); 2] = [
        ("GSHP Cooler", |cfg| Box::new(GshpCooler::new(cfg))),
        ("WSHP Cooler", |cfg| Box::new(WshpCooler::new(cfg))),
    ];
    for (class, build) in cases {
        let cfg = cooler_crankcase_config(class, Some(50.0), Some(10.0), None);
        let environment = cooling_env(21.0, 5.0);
        let mut eq = build(cfg.clone());
        let err = eq
            .init(&cfg, &environment)
            .expect_err("explicit positive crankcase draw must fail closed");
        assert!(
            err.to_string().contains("crankcase_heater_w"),
            "{class}: error must name crankcase_heater_w, got: {err}"
        );
    }
}

#[test]
fn hp_cooler_exposes_pair_identity_rtf_and_cooling_lockout_hooks() {
    let base = cooler_crankcase_config("ASHP Cooler", Some(50.0), Some(10.0), Some("pair-7"));
    let mut typed = base
        .typed::<crate::HeatPumpCoolerConfig>()
        .expect("typed cooler config");
    typed.min_oat_cooling_c = -5.0;
    let cfg =
        EquipmentConfig::from_typed("HP Cooler".to_string(), "ASHP Cooler".to_string(), typed)
            .expect("cooler config builds");
    let env = cooling_env(28.0, 35.0);
    let mut eq = HpCooler::ashp_cooler(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    assert_eq!(eq.compressor_pair_id(), Some("pair-7"));
    assert_eq!(eq.cooling_min_oat_c(), Some(-5.0));

    let ports = step_cooler(&mut eq, &env);
    assert!(ports.thermal[0].sensible_gain_w < 0.0);
    assert!(
        eq.last_compressor_rtf() > 0.0,
        "the cooler must expose the delivered compressor runtime fraction"
    );
}

#[test]
fn ashp_cooler_with_is_mini_split_uses_minisplit_crankcase_threshold() {
    let base = cooler_crankcase_config("ASHP Cooler", Some(15.0), None, None);
    let mut typed = base
        .typed::<crate::HeatPumpCoolerConfig>()
        .expect("typed cooler config");
    typed.common.is_mini_split = true;
    let cfg =
        EquipmentConfig::from_typed("HP Cooler".to_string(), "ASHP Cooler".to_string(), typed)
            .expect("cooler config builds");

    let mild = cooling_env(21.0, 5.0);
    let mut eq = HpCooler::ashp_cooler(cfg.clone());
    eq.init(&cfg, &mild).unwrap();
    step_cooler(&mut eq, &mild);
    assert_eq!(
        eq.telemetry().get(tk::CRANKCASE_KW),
        Some(0.0),
        "ASHP cooler with is_mini_split=true must default to the 0 C mini-split threshold and stay off at 5 C"
    );

    let cold = cooling_env(21.0, -5.0);
    let mut eq = HpCooler::ashp_cooler(cfg.clone());
    eq.init(&cfg, &cold).unwrap();
    step_cooler(&mut eq, &cold);
    assert_eq!(
        eq.telemetry().get(tk::CRANKCASE_KW),
        Some(15.0),
        "ASHP cooler with is_mini_split=true must energize below 0 C OAT"
    );
}
