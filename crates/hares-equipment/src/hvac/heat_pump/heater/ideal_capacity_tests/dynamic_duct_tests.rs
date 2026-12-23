//! Behavioral tests for dynamic ducted heating.

use super::*;
// ---- Dynamic duct heating tests -------------------------------------
use crate::hvac::duct_distribution::DynamicDuctResolution;
use crate::hvac::heat_pump::heater::HeaterStep;
use crate::{DuctConfig, HeatPumpCommonConfig, HeatPumpHeaterConfig};
use hares_types::ThermalCategory;

fn dynamic_heater_config(
    hp_w: f64,
    backup_w: f64,
    fan_w: f64,
    supply_ua_w_k: f64,
    return_ua_w_k: f64,
    supply_leak: f64,
    return_leak: f64,
) -> EquipmentConfig {
    let mut cfg = EquipmentConfig::from_typed(
        "dynamic duct HP".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                heating_capacity_w: Some(hp_w),
                heating_eir: Some(0.33),
                backup_capacity_w: Some(backup_w),
                backup_eir: Some(1.0),
                number_of_speeds: 1,
                fan_power_w: Some(fan_w),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig {
                    duct_zone_id: Some(2),
                    duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
                    duct_house_volume_m3: Some(500.0),
                    duct_supply_leakage_frac: Some(supply_leak),
                    duct_return_leakage_frac: Some(return_leak),
                    duct_supply_ua_w_k: Some(supply_ua_w_k),
                    duct_return_ua_w_k: Some(return_ua_w_k),
                    duct_supply_area_m2: Some(20.0),
                    duct_return_area_m2: Some(10.0),
                    duct_supply_r_m2_k_w: Some(1.0),
                    duct_return_r_m2_k_w: Some(1.0),
                    ..DuctConfig::default()
                },
                ..Default::default()
            },
            er_lockout_temp_c: Some(100.0),
            max_oat_supplemental_c: Some(21.0),
            er_setpoint_offset_c: Some(3.0),
            defrost: DefrostConfig::default(),
            ..Default::default()
        },
    )
    .unwrap();
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
    );
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), true.into());
    cfg
}

fn dynamic_heater_config_with(
    base: EquipmentConfig,
    name: &str,
    mutate: impl FnOnce(&mut HeatPumpHeaterConfig),
) -> EquipmentConfig {
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap();
    mutate(&mut typed);
    let mut cfg =
        EquipmentConfig::from_typed(name.to_string(), "ASHP Heater".to_string(), typed).unwrap();
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
    );
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), true.into());
    cfg
}

fn dynamic_heater_env(zone_temp_c: f64, outdoor_c: f64, duct_temp_c: f64) -> EnvironmentState {
    let mut env = make_env(zone_temp_c, 900);
    env.weather.outdoor_temp_c = outdoor_c;
    env.weather.outdoor_humidity_ratio = 0.002;
    env.zones.push(ZoneState {
        id: ZoneId(2),
        temperature_c: duct_temp_c,
        humidity_ratio: 0.004,
        volume_m3: 80.0,
    });
    env
}

fn balanced_context(infiltration: f64) -> hares_physics::duct_model::DuctStepContext {
    hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: infiltration,
        mechanical_supply_m3_s: 0.02,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
    }
}

fn served_and_duct(ports: &PortSlots) -> (f64, f64) {
    let served = ports
        .thermal
        .iter()
        .find(|a| a.zone == ZoneId(1))
        .map(|a| a.sensible_for_category(ThermalCategory::HvacHeating))
        .unwrap_or(0.0);
    let duct = ports
        .thermal
        .iter()
        .find(|a| a.zone == ZoneId(2))
        .map(|a| a.sensible_for_category(ThermalCategory::DuctLoss))
        .unwrap_or(0.0);
    (served, duct)
}

/// A refreshed positive request must re-stage a dynamic unit that committed
/// Off against the previous zero request, including backup when the new
/// request exceeds the heat pump's capacity.
#[test]
fn dynamic_refresh_re_stages_a_positive_request_after_an_off_commit() {
    let cfg = dynamic_heater_config(8_000.0, 4_000.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(22.0, -5.0, 10.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.0));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 12_000.0,
        degraded: false,
    })
    .unwrap();
    eq.refresh_ideal_capacity_staging(&env);

    assert_eq!(
        eq.core.operating_mode,
        OperatingMode::HeatingHPAndER,
        "the refreshed request must reactivate heating and engage the backup"
    );
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert!(
        served_and_duct(&ports).0 > 0.0,
        "the refreshed request must deliver heat"
    );
    assert!(
        eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0) > 0.0,
        "the request above heat-pump capacity must use the backup"
    );
}

#[test]
fn dynamic_heat_pump_ideal_inverse_closes_served_request() {
    const REQUEST_W: f64 = 4_000.0;
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    let humidity_ports: Vec<_> = eq
        .ports()
        .iter()
        .filter(|p| p.port_type == hares_types::PortType::Humidity)
        .collect();
    assert!(
        humidity_ports.len() >= 2,
        "dynamic ducted heating must declare humidity ports for served and duct zones"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W));
    assert!(
        eq.preview_hvac_call(&env),
        "a deliverable dynamic call must remain visible to the interlock"
    );
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let (served, duct) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-4,
        "served net delivery {served} must close the {REQUEST_W} W request"
    );
    assert!(
        duct.abs() > 1.0,
        "physical duct-zone gain must be nonzero: {duct}"
    );
    let served_total = ports
        .thermal
        .iter()
        .find(|a| a.zone == ZoneId(1))
        .map(|a| {
            a.sensible_for_category(ThermalCategory::HvacHeating)
                + a.latent_for_category(ThermalCategory::HvacHeating)
        })
        .unwrap_or(0.0);
    let thermal = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
    assert!(
        (thermal - served_total).abs() < 1e-4,
        "core thermal output {thermal} must match served-zone HvacHeating {served_total}"
    );
    let duct_loss = eq.telemetry().get(tk::DUCT_LOSS_W).unwrap();
    assert!(
        duct_loss > 0.0,
        "duct loss telemetry {duct_loss} must be positive"
    );
    let infiltration = eq.telemetry().get(tk::DUCT_INFILTRATION_W).unwrap();
    assert!(
        infiltration.is_finite(),
        "duct infiltration telemetry must be finite"
    );

    let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
    let runtime_fraction = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap();
    let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap();
    let DynamicDuctResolution::Dynamic {
        stage,
        conditions,
        context,
    } = eq
        .core
        .hvac
        .resolve_dynamic_duct_at_capacity(&env, 8_000.0)
        .unwrap()
    else {
        panic!("balanced context must resolve the dynamic stage");
    };
    let expected = stage
        .forward(
            &conditions,
            Some(&context),
            &hares_physics::duct_model::DuctOperation {
                part_load_ratio: plr,
                runtime_fraction,
                airstream_sensible_w: hp_w + fan_w,
                airstream_latent_w: 0.0,
                on_cycle_sensible_w: (hp_w + fan_w) / plr,
            },
        )
        .unwrap();
    assert!(
        (served - expected.served_sensible_w).abs() < 1e-6,
        "committed served heat {served} must match full-on return-plenum heat {}",
        expected.served_sensible_w
    );
    assert!(
        (duct - expected.duct_zone_sensible_w).abs() < 1e-6,
        "committed duct-zone heat {duct} must match full-on return-plenum heat {}",
        expected.duct_zone_sensible_w
    );
    hares_types::validate_port_core_thermal_consistency(
        eq.descriptor(),
        eq.core_output(),
        &empty,
        &ports,
        None,
    )
    .unwrap();
}

#[test]
fn dynamic_heat_pump_saturates_at_the_reachable_delivery_peak() {
    const HP_W: f64 = 5_000.0;
    for (label, plf_curve, backup_w, hp_lockout_c, expected_mode) in [
        ("default PLF", None, 0.0, -40.0, OperatingMode::HeatingHP),
        (
            "explicit identity PLF",
            Some("[[1,0,0]]"),
            0.0,
            -40.0,
            OperatingMode::HeatingHP,
        ),
        (
            "ER-only explicit identity PLF",
            Some("[[1,0,0]]"),
            5_000.0,
            100.0,
            OperatingMode::HeatingER,
        ),
    ] {
        let cfg = dynamic_heater_config_with(
            dynamic_heater_config(HP_W, backup_w, 0.0, 20.0, 10.0, 0.32, 0.02),
            "peak-limited heat pump",
            |typed| {
                typed.hp_lockout_temp_c = Some(hp_lockout_c);
                typed.defrost.control = crate::DefrostControl::Disabled;
                typed.common.plf_cd = Some(0.0);
                typed.common.plf_min = Some(1.0);
                typed.common.plf_max = Some(1.0);
                typed.common.eir_plr_coefficients = plf_curve.map(str::to_string);
            },
        );
        let env = dynamic_heater_env(20.0, -25.0, 5.0);
        let context = balanced_context(0.05);
        let stage = hares_physics::duct_model::DuctStage {
            mass_flow_kg_s: HP_W
                * crate::hvac::AIRFLOW_HEATING_M3_S_PER_W
                * crate::hvac::duct_distribution::STANDARD_AIR_DENSITY_KG_M3,
            supply_ua_w_k: 20.0,
            return_ua_w_k: 10.0,
            supply_leakage_frac: 0.32,
            return_leakage_frac: 0.02,
            interzone_mixing_kg_s: 0.0,
        }
        .prepare()
        .unwrap();
        let served_zone = &env.zones[0];
        let duct_zone = &env.zones[1];
        let conditions = hares_physics::duct_model::DuctConditions {
            zone_temp_c: served_zone.temperature_c,
            zone_humidity_ratio: served_zone.humidity_ratio,
            duct_zone_temp_c: duct_zone.temperature_c,
            duct_zone_humidity_ratio: duct_zone.humidity_ratio,
            outdoor_temp_c: env.weather.outdoor_temp_c,
            outdoor_humidity_ratio: env.weather.outdoor_humidity_ratio,
            outdoor_air_density_kg_m3: hares_physics::air_properties::moist_air_density_kg_m3(
                env.weather.pressure_pa(),
                env.weather.outdoor_temp_c,
                env.weather.outdoor_humidity_ratio,
            ),
        };
        let full_on_sensible_w = if expected_mode == OperatingMode::HeatingER {
            backup_w
        } else {
            HP_W
        };
        let model = hares_physics::duct_model::LinearAirstreamModel {
            full_on_sensible_w,
            full_on_latent_w: 0.0,
        };
        let unreachable = stage
            .invert_ideal(&conditions, &context, &model, 1_000_000.0, &[])
            .unwrap();
        assert!(unreachable.solution.is_none());
        let full = stage
            .forward(
                &conditions,
                Some(&context),
                &hares_physics::duct_model::DuctOperation {
                    part_load_ratio: 1.0,
                    runtime_fraction: 1.0,
                    airstream_sensible_w: full_on_sensible_w,
                    airstream_latent_w: 0.0,
                    on_cycle_sensible_w: full_on_sensible_w,
                },
            )
            .unwrap();
        assert!(
            unreachable.best_delivery_w > full.served_sensible_w + 1.0,
            "the fixture must peak above full-runtime delivery"
        );
        let peak = stage
            .invert_ideal(
                &conditions,
                &context,
                &model,
                unreachable.best_delivery_w,
                &[],
            )
            .unwrap()
            .solution
            .expect("the reachable peak must invert");
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(context);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: unreachable.best_delivery_w + 1.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), expected_mode);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let served = served_and_duct(&ports).0;
        assert!(
            (served - peak.forward.served_sensible_w).abs() < 1e-4,
            "{label}: served {served} W must saturate at the reachable peak {} W, not full-runtime {} W (PLR {})",
            peak.forward.served_sensible_w,
            full.served_sensible_w,
            eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap()
        );
    }
}

#[test]
fn dynamic_continuous_defrost_inverse_closes_attainable_plf_requests() {
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03),
        "dynamic continuous defrost PLF HP",
        |typed| {
            typed.common.plf_cd = Some(0.8);
            typed.common.plf_min = Some(0.6);
            typed.common.plf_max = Some(0.95);
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::OnDemand,
                strategy: crate::DefrostStrategy::Resistive,
                defrost_discrete_cycle: false,
                resistive_defrost_capacity_w: 1_000.0,
                resistive_defrost_zone_fraction: 0.5,
                ..DefrostConfig::default()
            };
        },
    );
    let mut env = dynamic_heater_env(18.0, 0.0, 5.0);
    env.weather.outdoor_humidity_ratio = 0.004;

    for index in 1..=100 {
        let plr = index as f64 / 100.0;
        let mut sampled = ASHPHeater::new(cfg.clone());
        sampled.init(&cfg, &env).unwrap();
        sampled.set_duct_step_context(balanced_context(0.03));
        assert_eq!(sampled.update_control(&env), OperatingMode::HeatingHP);
        sampled.core.hvac.runtime.duty_cycle = plr;
        let mut sampled_ports = PortSlots::from_declarations(sampled.ports());
        sampled
            .step(&env, Duration::from_secs(900), &mut sampled_ports)
            .unwrap();
        assert!(
            sampled.telemetry().get(tk::DEFROST_Q_W).unwrap_or(0.0) < 0.0,
            "the fixture must activate continuous resistive defrost"
        );
        let request = served_and_duct(&sampled_ports).0;
        if request <= 1.0 {
            continue;
        }
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context(0.03));
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let served = served_and_duct(&ports).0;
        assert!(
            (served - request).abs() < 1e-3,
            "PLR {plr} produced attainable request {request}, but continuous-defrost inversion served {served}"
        );
    }
}

#[test]
fn dynamic_heat_pump_steady_steps_allocate_nothing() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    let mut ports = PortSlots::from_declarations(eq.ports());
    for _ in 0..2 {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        ports.zero();
    }

    let before = hares_types::alloc_count::thread_allocations()
        .expect("this crate's test build installs the counting allocator");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let after = hares_types::alloc_count::thread_allocations()
        .expect("this crate's test build installs the counting allocator");
    assert_eq!(after - before, 0, "steady dynamic heat-pump step");
}

#[test]
fn dynamic_cold_snap_negative_hp_delivery_engages_affine_er_backup() {
    const REQUEST_W: f64 = 1_000.0;
    let cfg = dynamic_heater_config(1_000.0, 25_000.0, 0.0, 100.0, 10.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -10.0, 0.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(
        eq.update_control(&env),
        OperatingMode::HeatingHPAndER,
        "negative HP-only net delivery on bare ducts must engage backup"
    );
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W));
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let (served, _) = served_and_duct(&ports);
    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
    assert!(hp_w > 0.0, "compressor must run at full on the cold snap");
    assert!(
        er_w > 0.0,
        "affine ER backup must fill the duct-loss residual"
    );
    assert!(
        (served - REQUEST_W).abs() < 1e-2,
        "served net delivery {served} must close the {REQUEST_W} W request"
    );
    hares_types::validate_port_core_thermal_consistency(
        eq.descriptor(),
        eq.core_output(),
        &empty,
        &ports,
        None,
    )
    .unwrap();
}

#[test]
fn dynamic_affine_er_matches_committing_forward_when_plf_exceeds_one() {
    const REQUEST_W: f64 = 1_000.0;
    let base = dynamic_heater_config(1_000.0, 25_000.0, 0.0, 100.0, 10.0, 0.05, 0.03);
    let cfg = dynamic_heater_config_with(base, "plf_above_one_hp", |typed| {
        typed.common.plf_min = Some(1.2);
        typed.common.plf_max = Some(1.2);
        typed.defrost.control = crate::DefrostControl::Disabled;
    });
    let env = dynamic_heater_env(18.0, -10.0, 0.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let (served, _) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-2,
        "full-PLR emergency resistance must use the committing runtime fraction when PLF > 1: \
         requested {REQUEST_W} W, got {served} W"
    );
}

#[test]
fn dynamic_er_only_lockout_inverts_request_through_duct_model() {
    const REQUEST_W: f64 = 2_000.0;
    let cfg = dynamic_heater_config(6_000.0, 8_000.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -25.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let (served, _) = served_and_duct(&ports);
    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert!(eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0) > 0.0);
    assert!(
        (served - REQUEST_W).abs() < 1e-4,
        "ER-only served net delivery {served} must close {REQUEST_W} W"
    );
}

#[test]
fn dynamic_heat_pump_zero_ideal_request_previews_no_delivery() {
    let cfg = dynamic_heater_config(8_000.0, 8_000.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();

    assert!(
        !eq.preview_hvac_call(&env),
        "an arrived zero request must not preview compressor or backup delivery"
    );
    eq.update_control(&env);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert_eq!(served_and_duct(&ports).0, 0.0);
    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
}

#[test]
fn dynamic_forced_heating_delivery_predicate_uses_duct_hold_off() {
    let cfg = dynamic_heater_config(1_000.0, 0.0, 0.0, 100.0, 10.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -10.0, 0.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 1_000.0,
        degraded: false,
    })
    .unwrap();

    assert!(!eq.preview_hvac_call(&env));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 1_000.0));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert_eq!(served_and_duct(&ports).0, 0.0);
}

#[test]
fn dynamic_er_only_delivery_predicate_shares_power_limit_shed() {
    for forced in [false, true] {
        let cfg = dynamic_heater_config(6_000.0, 8_000.0, 0.0, 30.0, 12.0, 0.05, 0.03);
        let env = dynamic_heater_env(18.0, -25.0, 5.0);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context(0.03));
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1_000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        if forced {
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::HeatingER,
            })
            .unwrap();
        }
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 2_000.0,
            degraded: false,
        })
        .unwrap();

        assert!(
            !eq.ideal_capacity_has_delivery(&env, 21.0, 2_000.0),
            "forced={forced}: the predicate must predict the backup shed"
        );
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
        assert_eq!(served_and_duct(&ports).0, 0.0, "forced={forced}");
    }
}

#[test]
fn dynamic_cold_snap_delivery_predicate_accounts_for_backup_shed() {
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(1_000.0, 25_000.0, 0.0, 100.0, 10.0, 0.05, 0.03),
        "dynamic power-limited cold snap",
        |typed| typed.defrost.control = crate::DefrostControl::Disabled,
    );
    let env = dynamic_heater_env(18.0, 0.0, 0.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1_000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 1_000.0,
        degraded: false,
    })
    .unwrap();

    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
    assert_eq!(served_and_duct(&ports).0, 0.0);
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 1_000.0),
        "shedding backup leaves a net-negative HP-only step, so no heat is deliverable"
    );
}

#[test]
fn dynamic_hp_only_delivery_predicate_accounts_for_power_limit_scaling() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 0.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();

    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert_eq!(served_and_duct(&ports).0, 0.0);
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 4_000.0));
}

#[test]
fn dynamic_delivery_predicate_accounts_for_partial_bus_availability() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    for (energized_fraction, duct_temp_c) in [(0.1, 5.0), (0.0, 50.0)] {
        let mut env = dynamic_heater_env(18.0, -5.0, duct_temp_c);
        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = Some(1.0);
        env.grid.main_energized_fraction = energized_fraction;
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context(0.03));
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();

        let previewed = eq.preview_hvac_call(&env);
        let predicted = eq.ideal_capacity_has_delivery(&env, 21.0, 4_000.0);
        eq.update_control(&env);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let served = served_and_duct(&ports).0;
        assert_eq!(
            predicted,
            served > 1.0,
            "availability={energized_fraction}: predicate={predicted}, served={served}"
        );
        assert_eq!(
            previewed,
            served > 0.0,
            "availability={energized_fraction}: preview={previewed}, served={served}"
        );
    }
}

#[test]
fn dynamic_partial_bus_scales_duct_runtime_with_coil_and_fan() {
    const REQUEST_W: f64 = 4_000.0;
    const AVAILABILITY: f64 = 0.25;
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.08, 0.02);
    let run = |availability: f64| {
        let mut env = dynamic_heater_env(18.0, -5.0, 5.0);
        if availability < 1.0 {
            env.grid.voltage_pu = 0.0;
            env.grid.island_bus_voltage_pu = Some(1.0);
            env.grid.main_energized_fraction = availability;
        }
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context(0.03));
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let (served, duct) = served_and_duct(&ports);
        let infiltration = eq.telemetry().get(tk::DUCT_INFILTRATION_W).unwrap();
        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
        let runtime = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
        let airstream = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap()
            + eq.telemetry().get(tk::FAN_KW).unwrap();
        (env, eq, served, duct, infiltration, plr, runtime, airstream)
    };
    let full = run(1.0);
    let partial = run(AVAILABILITY);
    assert_eq!(
        full.5, partial.5,
        "availability must not change the inverse PLR"
    );
    assert!(
        full.4.abs() > 1.0,
        "the fixture must induce duct infiltration"
    );

    let DynamicDuctResolution::Dynamic {
        stage,
        conditions,
        context,
    } = partial
        .1
        .core
        .hvac
        .resolve_dynamic_duct_at_capacity(&partial.0, 8_000.0)
        .unwrap()
    else {
        panic!("balanced context must resolve the dynamic stage");
    };
    let expected = stage
        .forward(
            &conditions,
            Some(&context),
            &hares_physics::duct_model::DuctOperation {
                part_load_ratio: partial.5,
                runtime_fraction: full.6 * AVAILABILITY,
                airstream_sensible_w: partial.7,
                airstream_latent_w: 0.0,
                on_cycle_sensible_w: full.7 / full.5,
            },
        )
        .unwrap();
    assert!(
        (partial.2 - expected.served_sensible_w).abs() < 1e-6,
        "partial served heat {} must match the availability-composed forward result {}",
        partial.2,
        expected.served_sensible_w
    );
    assert!(
        (partial.3 - expected.duct_zone_sensible_w).abs() < 1e-6,
        "partial duct-zone heat {} must match the availability-composed forward result {}",
        partial.3,
        expected.duct_zone_sensible_w
    );
    assert!(
        (partial.4 - expected.infiltration_sensible_w).abs() < 1e-6,
        "partial infiltration {} must scale with fan runtime to {}",
        partial.4,
        expected.infiltration_sensible_w
    );
}

#[test]
fn dynamic_fuel_backup_delivery_predicate_matches_voltage_response() {
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(6_000.0, 8_000.0, 0.0, 60.0, 10.0, 0.05, 0.03),
        "dynamic dual-fuel sag HP",
        |typed| typed.common.backup_fuel = Some(hares_types::FuelType::Gas),
    );
    let mut env = dynamic_heater_env(18.0, -25.0, 0.0);
    env.grid.voltage_pu = 0.3;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 2_000.0,
        degraded: false,
    })
    .unwrap();

    let previewed = eq.preview_hvac_call(&env);
    eq.update_control(&env);
    let predicted = eq.ideal_capacity_has_delivery(&env, 21.0, 2_000.0);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served = served_and_duct(&ports).0;
    assert_eq!(
        predicted,
        served > 1.0,
        "predicate={predicted}, served={served}"
    );
    assert_eq!(
        previewed,
        served > 0.0,
        "preview={previewed}, served={served}"
    );
}

#[test]
fn dynamic_heating_fails_closed_without_context_and_on_invalid_leakage() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    let err = eq
        .step(&env, Duration::from_secs(900), &mut make_ports())
        .unwrap_err();
    assert!(
        err.to_string().contains("DuctStepContext"),
        "missing context must fail closed, got {err}"
    );

    let bad = dynamic_heater_config(8_000.0, 0.0, 300.0, 1_000.0, 1.0, 0.9, 0.03);
    let mut bad_eq = ASHPHeater::new(bad.clone());
    let err = bad_eq
        .init(&bad, &env)
        .expect_err("f_s >= B_s must fail closed at init");
    assert!(err.to_string().contains("k = B_s - f_s"), "got {err}");
}

#[test]
fn dynamic_heating_unknown_direction_falls_back_to_static_without_error() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.0,
        mechanical_exhaust_m3_s: 0.0,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
    });
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports)
        .expect("unknown direction must degrade to static fallback");
    let (served, _) = served_and_duct(&ports);

    let mut static_typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap();
    static_typed.common.duct.duct_supply_ua_w_k = None;
    static_typed.common.duct.duct_return_ua_w_k = None;
    let mut static_cfg = EquipmentConfig::from_typed(
        "static modeled HP".to_string(),
        "ASHP Heater".to_string(),
        static_typed,
    )
    .unwrap();
    static_cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
    );
    static_cfg
        .test_extras_mut()
        .insert("use_ideal_capacity".to_string(), true.into());
    let mut static_eq = ASHPHeater::new(static_cfg.clone());
    static_eq.init(&static_cfg, &env).unwrap();
    static_eq
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .unwrap();
    static_eq.update_control(&env);
    let mut static_ports = PortSlots::from_declarations(static_eq.ports());
    static_eq
        .step(&env, Duration::from_secs(900), &mut static_ports)
        .unwrap();
    let (static_served, _) = served_and_duct(&static_ports);
    assert!(
        (served - static_served).abs() < 1e-9,
        "unknown direction must match the equivalent static controller: \
             fallback {served}, static {static_served}"
    );
}

#[test]
fn dynamic_unknown_direction_keeps_variable_speed_curve_selection() {
    let mut cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let mut typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap();
    typed.common.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
    typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0, 12_000.0]);
    typed.common.stage_heating_eirs = Some(vec![0.33, 0.33, 0.33]);
    typed.defrost.control = crate::DefrostControl::Disabled;
    cfg = EquipmentConfig::from_typed(
        "dynamic unknown variable-speed HP".to_string(),
        "ASHP Heater".to_string(),
        typed,
    )
    .unwrap();
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
    );
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), true.into());
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.0,
        mechanical_exhaust_m3_s: 0.0,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
    });
    let zone_temp_c = env.zones[0].temperature_c;
    let source_temp_c = eq.core.source_temp.compute(&env);
    let (raw, _) =
        eq.core
            .hvac
            .curve_corrected_selection(true, 5_000.0, zone_temp_c, source_temp_c, 1.0);
    let before = hares_types::alloc_count::thread_allocations()
        .expect("this crate's test build installs the counting allocator");
    let selected = eq.core.dynamic_heater_speed_selection(
        &env,
        eq.core.step_defrost(&env, 900.0),
        zone_temp_c,
        5_000.0,
        raw,
        true,
    );
    let after = hares_types::alloc_count::thread_allocations()
        .expect("this crate's test build installs the counting allocator");
    assert_eq!(after - before, 0, "unknown-direction selection allocates");
    assert_eq!(selected.speed_index, raw.speed_index);
    assert_eq!(selected.speed_frac, raw.speed_frac);
    assert_eq!(selected.part_load_ratio, raw.part_load_ratio);
}

#[test]
fn dynamic_unknown_direction_er_preview_respects_power_limit() {
    let mut cfg = dynamic_heater_config(8_000.0, 8_000.0, 0.0, 30.0, 12.0, 0.05, 0.03);
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), false.into());
    let mut env = dynamic_heater_env(17.0, -25.0, 5.0);
    env.time_res = ChronoDuration::seconds(60);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.0,
        mechanical_exhaust_m3_s: 0.0,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
    });
    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "an uncapped static-fallback ER call must remain visible"
    );
    let mut capped = ASHPHeater::new(cfg.clone());
    capped.init(&cfg, &env).unwrap();
    capped.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.0,
        mechanical_exhaust_m3_s: 0.0,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
    });
    capped
        .apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1_000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
    capped.prepare_control(&env);
    assert!(!capped.core.use_ideal);

    assert!(
        !capped.preview_hvac_call(&env),
        "shedding ER must suppress the static-fallback ER-only preview"
    );
    assert_eq!(capped.update_control(&env), OperatingMode::HeatingER);
    let mut ports = PortSlots::from_declarations(capped.ports());
    capped
        .step(&env, Duration::from_secs(60), &mut ports)
        .unwrap();
    assert_eq!(served_and_duct(&ports).0, 0.0);
}

#[test]
fn dynamic_unknown_direction_delivery_predicate_respects_heat_pump_lockout() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -25.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.0,
        mechanical_exhaust_m3_s: 0.0,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
    });
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 4_000.0),
        "a locked-out compressor without backup cannot deliver through the static fallback"
    );
}

#[test]
fn dynamic_heat_pump_separates_plr_and_runtime_fraction() {
    const REQUEST_W: f64 = 4_000.0;
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let (served, _) = served_and_duct(&ports);
    assert!((served - REQUEST_W).abs() < 1e-4, "served {served}");
    let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
    let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
    let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
    assert!(plr > 0.0 && plr < 1.0, "plr {plr}");
    assert!(plf < 1.0 && plf > 0.0, "plf {plf}");
    assert!(
        (rtf - (plr / plf).clamp(0.0, 1.0)).abs() < 1e-9,
        "runtime fraction {rtf} must equal clamp(plr/plf), plr={plr}, plf={plf}"
    );
    assert!(rtf > plr, "cycling degradation must make rtf exceed plr");
}

#[test]
fn dynamic_continuous_resistive_defrost_heat_is_included_and_closes_request() {
    const REQUEST_W: f64 = 4_000.0;
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(8_000.0, 0.0, 0.0, 30.0, 12.0, 0.05, 0.03),
        "dynamic defrost HP",
        |typed| {
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::OnDemand,
                strategy: crate::DefrostStrategy::Resistive,
                defrost_discrete_cycle: false,
                resistive_defrost_capacity_w: 1_000.0,
                resistive_defrost_zone_fraction: 0.5,
                ..DefrostConfig::default()
            };
        },
    );
    let mut env = dynamic_heater_env(18.0, 0.0, 5.0);
    env.weather.outdoor_humidity_ratio = 0.004;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let (served, _) = served_and_duct(&ports);
    let defrost_q = eq.telemetry().get(tk::DEFROST_Q_W).unwrap_or(0.0);
    assert!(
        defrost_q < 0.0,
        "fixture must activate continuous resistive defrost"
    );
    assert!(
        (served - REQUEST_W).abs() < 1e-2,
        "continuous defrost heat must be included: served {served} vs {REQUEST_W}"
    );
}
#[test]
fn dynamic_continuous_defrost_backup_preserves_pre_defrost_compressor_power() {
    const REQUEST_W: f64 = 1_000.0;
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(1_000.0, 25_000.0, 0.0, 100.0, 10.0, 0.05, 0.03),
        "dynamic defrost backup HP",
        |typed| {
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::OnDemand,
                strategy: crate::DefrostStrategy::Resistive,
                defrost_discrete_cycle: false,
                resistive_defrost_capacity_w: 1_000.0,
                resistive_defrost_zone_fraction: 0.5,
                ..DefrostConfig::default()
            };
        },
    );
    let env = dynamic_heater_env(18.0, 0.0, 0.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, REQUEST_W));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let (served, _) = served_and_duct(&ports);
    assert!((served - REQUEST_W).abs() < 1e-6, "served {served}");
    assert!(eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0) > 0.0);
    let time_fraction = eq.telemetry().get(tk::DEFROST_TIME_FRACTION).unwrap();
    assert!(time_fraction > 0.0, "fixture must activate defrost");
    let eir_ratio = eq.telemetry().get(tk::EIR_RATIO).unwrap();
    let expected_compressor_w = 1_000.0 * 0.33 * eir_ratio * 0.954 * (1.0 - time_fraction);
    let compressor_w = eq.core_output().performance.main_power_w.unwrap();
    assert!(
        (compressor_w - expected_compressor_w).abs() < 1e-6,
        "compressor power must use pre-defrost capacity without the element draw: \
             got {compressor_w}, expected {expected_compressor_w}"
    );
}

#[test]
fn dynamic_reverse_cycle_defrost_routes_latent_moisture_and_closes_sensible_request() {
    const REQUEST_W: f64 = 4_000.0;
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03),
        "dynamic reverse defrost HP",
        |typed| {
            typed.heating_shr = Some(0.8);
            typed.defrost.defrost_discrete_cycle = false;
        },
    );
    let env = dynamic_heater_env(18.0, 0.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let (served, _) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-6,
        "sensible delivery must close the request during latent-producing defrost: {served}, latent={}, defrost={}, plr={}",
        eq.telemetry().get(tk::HEATING_LATENT_W).unwrap_or(-1.0),
        eq.telemetry().get(tk::DEFROST_ACTIVE).unwrap_or(-1.0),
        eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(-1.0),
    );
    let served_moisture = ports
        .humidity
        .iter()
        .find(|accumulator| accumulator.zone == ZoneId(1))
        .map(|accumulator| accumulator.moisture_mass_flow_kg_s)
        .unwrap_or(0.0);
    let duct_moisture = ports
        .humidity
        .iter()
        .find(|accumulator| accumulator.zone == ZoneId(2))
        .map(|accumulator| accumulator.moisture_mass_flow_kg_s)
        .unwrap_or(0.0);
    assert!(
        served_moisture != 0.0,
        "served humidity transport must be written"
    );
    assert!(
        duct_moisture != 0.0,
        "duct-zone humidity transport must be written"
    );
    hares_types::validate_port_core_thermal_consistency(
        eq.descriptor(),
        eq.core_output(),
        &empty,
        &ports,
        None,
    )
    .unwrap();
}

/// A dynamic forward result with positive sensible heat but a larger negative
/// latent contribution must hold off rather than publish negative net heating.
#[test]
fn dynamic_latent_dominated_forward_result_holds_off() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.50, 0.03);
    let mut env = dynamic_heater_env(18.0, 18.0, 18.0);
    env.weather.outdoor_humidity_ratio = 0.0;
    env.zones[0].humidity_ratio = 0.02;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.core.operating_mode = OperatingMode::HeatingHP;
    eq.core.hvac.runtime.duty_cycle = 1.0;
    let step = HeaterStep {
        thermal_output_w: 100.0,
        on_cycle_sensible_w: 100.0,
        electric_w: 0.0,
        compressor_w: 0.0,
        fan_w: 0.0,
        backup_er_w: 0.0,
        pan_heater_w: 0.0,
        hp_capacity_w: 100.0,
        er_capacity_w: 0.0,
        backup_thermal_w: 0.0,
        er_stages_on: 0,
        defrost_active: false,
        defrost_time_fraction: 0.0,
        defrost_extra_power_w: 0.0,
        defrost_q_w: 0.0,
        defrost_capacity_multiplier: 1.0,
        fuel_w: 0.0,
        cap_ratio: 1.0,
        cap_ratio_raw: 1.0,
        eir_ratio: 1.0,
        latent_gain_w: 0.0,
        pump_w: 0.0,
        crankcase_w: 0.0,
        nominal_draw_w: None,
    };

    let delivery = eq
        .core
        .compute_step_dynamic_delivery(&env, &step)
        .unwrap()
        .expect("the dynamic duct resolution applies");

    assert!(
        delivery.held_off,
        "positive sensible heat with a larger negative latent contribution must hold off: {delivery:?}"
    );
    assert_eq!(delivery.served_sensible_w, 0.0);
    assert_eq!(delivery.served_latent_w, 0.0);
}

#[test]
fn dynamic_discrete_resistive_defrost_heat_closes_attainable_request() {
    const REQUEST_W: f64 = 300.0;
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(8_000.0, 0.0, 0.0, 30.0, 12.0, 0.05, 0.03),
        "dynamic discrete defrost HP",
        |typed| {
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::OnDemand,
                strategy: crate::DefrostStrategy::Resistive,
                defrost_discrete_cycle: true,
                resistive_defrost_capacity_w: 1_000.0,
                resistive_defrost_zone_fraction: 0.5,
                ..DefrostConfig::default()
            };
        },
    );
    let mut env = dynamic_heater_env(18.0, 0.0, 5.0);
    env.time_res = ChronoDuration::seconds(60);
    env.weather.outdoor_humidity_ratio = 0.004;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.core.defrost_cycle_tracker.state =
        crate::hvac::heat_pump::defrost::DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let (served, _) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-6,
        "discrete defrost heat must close the attainable request: served {served} W, plr={}, hp={}, er={}, fan={}",
        eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(-1.0),
        eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(-1.0),
        eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(-1.0),
        eq.telemetry().get(tk::FAN_KW).unwrap_or(-1.0),
    );
    assert!(eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0) > 0.0);
    assert!(eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0) > 0.0);
}

#[test]
fn dynamic_net_inverted_non_ideal_step_stops_heating_power() {
    let mut cfg = dynamic_heater_config(1_000.0, 0.0, 0.0, 100.0, 10.0, 0.05, 0.03);
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), false.into());
    let mut env = dynamic_heater_env(18.0, -10.0, 0.0);
    env.time_res = ChronoDuration::seconds(60);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    assert!(
        !eq.preview_hvac_call(&env),
        "the preview must not claim delivery from a net-inverted cycling step"
    );
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let (served, duct) = served_and_duct(&ports);
    assert_eq!(served, 0.0);
    assert_eq!(duct, 0.0);
    assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
    assert_eq!(
        eq.core_output()
            .flows
            .electric_w
            .map(|power| power.net_consumption_w()),
        Some(0.0),
        "a held-off heating step must not keep consuming compressor power"
    );
    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::Off)
    );
}

#[test]
fn dynamic_held_off_switchover_accounts_only_for_standby_power() {
    let mut cfg = dynamic_heater_config_with(
        dynamic_heater_config(1_000.0, 0.0, 0.0, 100.0, 10.0, 0.05, 0.03),
        "dynamic held-off transfer HP",
        |typed| typed.crankcase_heater_w = Some(50.0),
    );
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), false.into());
    let mut env = dynamic_heater_env(20.0, -10.0, 0.0);
    env.time_res = ChronoDuration::seconds(60);
    env.grid.voltage_pu = 0.0;
    env.grid.island_bus_voltage_pu = Some(1.0);
    env.grid.main_energized_fraction = 0.5;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    eq.apply_control(&ControlSignal::DutyCycle {
        on_fraction: 0.5,
        period_s: None,
        component: None,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    assert_eq!(served_and_duct(&ports).0, 0.0);
    let served_w = ports.electrical.load_power_w;
    assert!(
        served_w > 0.0,
        "the part-duty fixture must retain standby crankcase power"
    );
    assert!(
        (ports.electrical.switchover_unserved_w - served_w).abs() < 1e-9,
        "at 50% availability, held-off standby power must split equally: served={served_w}, unserved={}",
        ports.electrical.switchover_unserved_w
    );
}

#[test]
fn dynamic_non_ideal_defrost_preview_matches_commit() {
    for supply_ua_w_k in [30.0, 60.0, 100.0, 150.0] {
        for zone_temp_c in [19.4, 19.7, 20.0] {
            let mut cfg = dynamic_heater_config(8_000.0, 0.0, 0.0, supply_ua_w_k, 10.0, 0.05, 0.03);
            cfg.test_extras_mut()
                .insert("use_ideal_capacity".to_string(), false.into());
            let mut typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap();
            typed.heating_shr = Some(0.8);
            typed.defrost.defrost_discrete_cycle = false;
            cfg = EquipmentConfig::from_typed(
                "dynamic cycling defrost HP".to_string(),
                "ASHP Heater".to_string(),
                typed,
            )
            .unwrap();
            cfg.test_extras_mut().insert(
                "biquadratic_coeffs".to_string(),
                "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
            );
            cfg.test_extras_mut()
                .insert("use_ideal_capacity".to_string(), false.into());
            let mut env = dynamic_heater_env(zone_temp_c, 0.0, 0.0);
            env.weather.outdoor_humidity_ratio = 0.004;
            env.time_res = ChronoDuration::seconds(60);
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.set_duct_step_context(balanced_context(0.02));
            eq.prepare_control(&env);
            let previewed = eq.preview_hvac_call(&env);
            assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

            let served = served_and_duct(&ports).0;
            assert!(
                eq.telemetry().get(tk::DEFROST_ACTIVE).unwrap() > 0.0,
                "UA={supply_ua_w_k}, zone={zone_temp_c}: fixture must activate defrost"
            );
            assert_eq!(
                previewed,
                served > 0.0,
                "UA={supply_ua_w_k}, zone={zone_temp_c}: preview={previewed}, served={served}, plr={}",
                eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap()
            );
        }
    }
}

#[test]
fn dynamic_cold_snap_holds_off_when_even_full_er_cannot_overcome_ducts() {
    let cfg = dynamic_heater_config(1_000.0, 1_000.0, 0.0, 100.0, 10.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -10.0, 0.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.02));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 1_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(
        eq.update_control(&env),
        OperatingMode::Off,
        "a request no achievable operating point can deliver net must hold off"
    );
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let (served, duct) = served_and_duct(&ports);
    assert_eq!(served, 0.0, "held-off step delivers no served heat");
    assert_eq!(duct, 0.0, "held-off step deposits no duct-zone gain");
    assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 1_000.0));
}

#[test]
fn dynamic_affine_er_engagement_is_continuous_at_zero_residual() {
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let full_cfg = dynamic_heater_config(8_000.0, 0.0, 0.0, 30.0, 12.0, 0.05, 0.03);
    let mut full = ASHPHeater::new(full_cfg.clone());
    full.init(&full_cfg, &env).unwrap();
    full.set_duct_step_context(balanced_context(0.03));
    full.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 1_000_000.0,
        degraded: false,
    })
    .unwrap();
    full.update_control(&env);
    let empty = PortSlots::from_declarations(full.ports());
    let mut ports = empty.clone();
    full.step(&env, Duration::from_secs(900), &mut ports)
        .unwrap();
    let (full_on_served, _) = served_and_duct(&ports);
    assert!(full_on_served > 0.0);

    let run = |request_w: f64| -> (OperatingMode, f64, f64) {
        let cfg = dynamic_heater_config(8_000.0, 8_000.0, 0.0, 30.0, 12.0, 0.05, 0.03);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context(0.03));
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .unwrap();
        let mode = eq.update_control(&env);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let er = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        let (served, _) = served_and_duct(&ports);
        (mode, er, served)
    };

    let below = run(full_on_served - 1.0);
    assert_eq!(below.0, OperatingMode::HeatingHP);
    assert_eq!(below.1, 0.0);
    assert!((below.2 - (full_on_served - 1.0)).abs() < 1e-2);

    let above = run(full_on_served + 1.0);
    assert_eq!(above.0, OperatingMode::HeatingHPAndER);
    assert!(
        above.1 > 0.0 && above.1 < 50.0,
        "residual engagement must start continuously from zero, got {} W",
        above.1
    );
    assert!((above.2 - (full_on_served + 1.0)).abs() < 1e-2);
}
#[test]
fn dynamic_continuous_defrost_curtailment_preserves_duct_zone_energy() {
    const LOAD_FRACTION: f64 = 0.5;
    const AIRFLOW_M3_S_PER_W: f64 = 5.0e-5;
    const AIRFLOW_M3_S: f64 = 8_000.0 * AIRFLOW_M3_S_PER_W;
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(8_000.0, 0.0, 300.0, 60.0, 10.0, 0.05, 0.03),
        "dynamic curtailed defrost HP",
        |typed| {
            typed.common.airflow_m3_s_per_w = Some(AIRFLOW_M3_S_PER_W);
            typed.defrost = DefrostConfig {
                control: crate::DefrostControl::OnDemand,
                strategy: crate::DefrostStrategy::Resistive,
                defrost_discrete_cycle: false,
                resistive_defrost_capacity_w: 1_000.0,
                resistive_defrost_zone_fraction: 0.5,
                ..DefrostConfig::default()
            };
        },
    );
    let mut env = dynamic_heater_env(18.0, 0.0, 0.0);
    env.weather.outdoor_humidity_ratio = 0.004;
    let context = balanced_context(0.02);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(context);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::LoadFraction {
        fraction: LOAD_FRACTION,
    })
    .unwrap();
    eq.update_control(&env);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let telemetry = eq.telemetry();
    let plr = telemetry.get(tk::PART_LOAD_RATIO).unwrap();
    let runtime_fraction = telemetry.get(tk::RUNTIME_FRACTION).unwrap();
    let hp_w = telemetry.get(tk::HP_CAPACITY_W).unwrap();
    let er_w = telemetry.get(tk::ER_CAPACITY_W).unwrap();
    let fan_w = telemetry.get(tk::FAN_KW).unwrap();
    assert!(plr > 0.0 && runtime_fraction > 0.0 && er_w > 0.0);
    assert!(telemetry.get(tk::DEFROST_Q_W).unwrap() < 0.0);

    // Reconstruct full-on heat from the published average components. Each
    // component carries the curtailment exactly once.
    let on_cycle_sensible_w = (hp_w + fan_w) / plr + er_w / runtime_fraction;
    let stage = hares_physics::duct_model::DuctStage {
        mass_flow_kg_s: AIRFLOW_M3_S * crate::hvac::duct_distribution::STANDARD_AIR_DENSITY_KG_M3,
        supply_ua_w_k: 60.0,
        return_ua_w_k: 10.0,
        supply_leakage_frac: 0.05,
        return_leakage_frac: 0.03,
        interzone_mixing_kg_s: 0.0,
    }
    .prepare()
    .unwrap();
    let served = &env.zones[0];
    let duct = &env.zones[1];
    let conditions = hares_physics::duct_model::DuctConditions {
        zone_temp_c: served.temperature_c,
        zone_humidity_ratio: served.humidity_ratio,
        duct_zone_temp_c: duct.temperature_c,
        duct_zone_humidity_ratio: duct.humidity_ratio,
        outdoor_temp_c: env.weather.outdoor_temp_c,
        outdoor_humidity_ratio: env.weather.outdoor_humidity_ratio,
        outdoor_air_density_kg_m3: hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            env.weather.outdoor_temp_c,
            env.weather.outdoor_humidity_ratio,
        ),
    };
    let expected = stage
        .forward(
            &conditions,
            Some(&context),
            &hares_physics::duct_model::DuctOperation {
                part_load_ratio: plr,
                runtime_fraction,
                airstream_sensible_w: hp_w + er_w + fan_w,
                airstream_latent_w: 0.0,
                on_cycle_sensible_w,
            },
        )
        .unwrap();
    let (served_w, duct_w) = served_and_duct(&ports);
    assert!(
        (served_w - expected.served_sensible_w).abs() < 1e-6,
        "served={served_w}, expected={}, duct={duct_w}, expected_duct={}, plr={plr}, rtf={runtime_fraction}, hp={hp_w}, er={er_w}, fan={fan_w}",
        expected.served_sensible_w,
        expected.duct_zone_sensible_w
    );
    assert!(
        (duct_w - expected.duct_zone_sensible_w).abs() < 1e-6,
        "curtailment must scale continuous defrost heat once: committed={duct_w}, expected={}",
        expected.duct_zone_sensible_w
    );
}

#[test]
fn dynamic_variable_speed_ideal_heat_pump_closes_request() {
    const REQUEST_W: f64 = 6_000.0;
    let mut cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let mut typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap();
    typed.common.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
    typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 10_000.0]);
    typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
    cfg = EquipmentConfig::from_typed(
        "dynamic variable HP".to_string(),
        "ASHP Heater".to_string(),
        typed,
    )
    .unwrap();
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
    );
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), true.into());
    let env = dynamic_heater_env(18.0, 8.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let (served, _) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-2,
        "variable-speed dynamic HP must close {REQUEST_W} W, got {served}"
    );
    let speed_frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap();
    assert!(
        speed_frac > 0.0 && speed_frac < 1.0,
        "a request between stage capacities must retain its interpolated bracket, got {speed_frac}"
    );
    let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
    assert!(
        (plr - 1.0).abs() < 1e-9,
        "an interpolated variable-speed bracket runs at full PLR, got {plr}"
    );
    hares_types::validate_port_core_thermal_consistency(
        eq.descriptor(),
        eq.core_output(),
        &empty,
        &ports,
        None,
    )
    .unwrap();

    ports.zero();
    for _ in 0..2 {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        ports.zero();
    }
    let before = hares_types::alloc_count::thread_allocations()
        .expect("this crate's test build installs the counting allocator");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let after = hares_types::alloc_count::thread_allocations()
        .expect("this crate's test build installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "steady variable-speed dynamic selection and delivery must allocate nothing"
    );
}

#[test]
fn dynamic_full_load_bracket_preview_uses_runtime_fraction_when_plf_exceeds_one() {
    let base = dynamic_heater_config(4_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let cfg = dynamic_heater_config_with(base, "plf_above_one_variable_hp", |typed| {
        typed.common.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
        typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 10_000.0]);
        typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
        typed.common.plf_min = Some(1.2);
        typed.common.plf_max = Some(1.2);
        typed.defrost.control = crate::DefrostControl::Disabled;
    });
    let env = dynamic_heater_env(18.0, 8.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    let step_defrost = eq.core.step_defrost(&env, 900.0);
    let preview = eq
        .core
        .dynamic_hp_full_served_w(&env, step_defrost, 0, 0.0)
        .unwrap()
        .expect("dynamic bracket preview");

    let DynamicDuctResolution::Dynamic {
        stage,
        conditions,
        context,
    } = eq
        .core
        .hvac
        .resolve_dynamic_duct_at_capacity(&env, 4_000.0)
        .unwrap()
    else {
        panic!("expected dynamic duct resolution");
    };
    let expected = stage
        .forward(
            &conditions,
            Some(&context),
            &hares_physics::duct_model::DuctOperation {
                part_load_ratio: 1.0,
                runtime_fraction: 1.0 / 1.2,
                airstream_sensible_w: 4_019.2,
                airstream_latent_w: 0.0,
                on_cycle_sensible_w: 4_019.2,
            },
        )
        .unwrap()
        .served_sensible_w;
    assert!(
        (preview - expected).abs() < 1e-9,
        "full-load bracket preview must evaluate PLR / PLF runtime: expected {expected}, got {preview}"
    );
}

#[test]
fn dynamic_variable_speed_crossover_uses_runtime_fraction_when_plf_exceeds_one() {
    let base = dynamic_heater_config(3_000.0, 0.0, 300.0, 0.0, 0.0, 0.42, 0.02);
    let cfg = dynamic_heater_config_with(base, "plf_above_one_crossover_hp", |typed| {
        typed.common.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
        typed.common.stage_heating_capacities_w = Some(vec![10_000.0, 20_000.0, 30_000.0]);
        typed.common.stage_heating_eirs = Some(vec![0.33, 0.33, 0.33]);
        typed.common.plf_cd = Some(0.05);
        typed.common.plf_min = Some(1.2);
        typed.common.plf_max = Some(1.2);
        typed.defrost.control = crate::DefrostControl::Disabled;
        typed.hp_lockout_temp_c = Some(-40.0);
    });
    let env = dynamic_heater_env(18.0, -25.0, 5.0);
    let context = hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: 0.2,
        mechanical_supply_m3_s: 0.22,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Supply,
    };
    let mut crossover_eq = ASHPHeater::new(cfg.clone());
    crossover_eq.init(&cfg, &env).unwrap();
    crossover_eq.set_duct_step_context(context);
    let crate::hvac::duct_distribution::DynamicDuctBase::Dynamic(model) = crossover_eq
        .core
        .hvac
        .resolve_dynamic_duct_base(&env)
        .unwrap()
    else {
        panic!("expected dynamic duct resolution");
    };
    let rho = model.conditions.outdoor_air_density_kg_m3;
    let k_low = model
        .geometry
        .duct_imbalance_m3_s_at_capacity(10_000.0, rho);
    let k_high = model
        .geometry
        .duct_imbalance_m3_s_at_capacity(20_000.0, rho);
    let expected_crossover = (0.20 * 1.2 - k_low) / (k_high - k_low);
    let actual_crossover = crossover_eq
        .core
        .dynamic_speed_imbalance_breakpoint(&env, 0, 1_000.0)
        .unwrap_or_else(|| {
            panic!(
                "the mechanical imbalance must cross inside this bracket: k_low={k_low}, k_high={k_high}, expected={expected_crossover}"
            )
        });
    assert!(
        (actual_crossover - expected_crossover).abs() < 1e-12,
        "the crossover must target baseline imbalance / runtime: expected {expected_crossover}, got {actual_crossover}"
    );
}

#[test]
fn dynamic_variable_speed_requests_close_across_brackets() {
    let make_config = |supply_ua_w_k| {
        let mut cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, supply_ua_w_k, 12.0, 0.05, 0.03);
        let mut typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap();
        typed.common.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
        typed.common.stage_heating_capacities_w = Some(vec![4_000.0, 7_000.0, 10_000.0]);
        typed.common.stage_heating_eirs = Some(vec![0.33, 0.33, 0.33]);
        cfg = EquipmentConfig::from_typed(
            "dynamic variable HP brackets".to_string(),
            "ASHP Heater".to_string(),
            typed,
        )
        .unwrap();
        cfg.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
        );
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
        cfg
    };

    for supply_ua in [5.0, 30.0, 80.0] {
        let cfg = make_config(supply_ua);
        for request_w in [500.0, 4_000.0, 4_500.0, 6_000.0, 6_500.0] {
            let env = dynamic_heater_env(18.0, 8.0, 5.0);
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.set_duct_step_context(balanced_context(0.03));
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&env);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            let (served, _) = served_and_duct(&ports);
            assert!(
                (served - request_w).abs() < 1e-2,
                "UA={supply_ua}, request={request_w}: served={served}, speed={}x{}, PLR={}",
                eq.telemetry().get(tk::SPEED_INDEX).unwrap(),
                eq.telemetry().get(tk::SPEED_FRAC).unwrap(),
                eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap()
            );
            let speed_frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap();
            if speed_frac > 0.0 {
                assert!(
                    (eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap() - 1.0).abs() < 1e-9,
                    "UA={supply_ua}, request={request_w}: interpolated brackets must run at full PLR"
                );
            }
        }
    }
}

#[test]
fn dynamic_capacity_limit_does_not_overshoot_an_attainable_request() {
    const REQUEST_W: f64 = 400.0;
    let cfg = dynamic_heater_config(8_000.0, 0.0, 0.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, 8.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.25 })
        .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let (served, _) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-4,
        "the capacity-capped inverse and commit must close {REQUEST_W} W, got {served} W \
             (hp={}, plr={}, duct_loss={})",
        eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(-1.0),
        eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(-1.0),
        eq.telemetry().get(tk::DUCT_LOSS_W).unwrap_or(-1.0),
    );
}

#[test]
fn dynamic_low_speed_stage_validates_its_own_supply_bypass() {
    let cfg = dynamic_heater_config_with(
        dynamic_heater_config(8_000.0, 0.0, 0.0, 100.0, 10.0, 0.2, 0.03),
        "dynamic low-stage bypass HP",
        |typed| {
            typed.common.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
            typed.common.stage_heating_capacities_w = Some(vec![1_000.0, 10_000.0]);
            typed.common.stage_heating_eirs = Some(vec![0.33, 0.33]);
        },
    );
    let env = dynamic_heater_env(18.0, 8.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 100.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&env);
    let err = eq
        .step(
            &env,
            Duration::from_secs(900),
            &mut PortSlots::from_declarations(eq.ports()),
        )
        .expect_err("the selected low stage has f_s >= B_s and must fail closed");
    assert!(err.to_string().contains("k = B_s - f_s"), "got {err}");
}

#[test]
fn dynamic_variable_speed_selects_the_lowest_root_across_an_interior_extremum() {
    let mut cfg = dynamic_heater_config(3_000.0, 0.0, 300.0, 0.0, 0.0, 0.375, 0.02);
    let mut typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap();
    typed.common.duct.duct_latitude_deg = Some(33.45);
    typed.common.duct.duct_longitude_deg = Some(-112.02);
    typed.common.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
    typed.common.stage_heating_capacities_w = Some(vec![10_000.0, 20_000.0, 30_000.0]);
    typed.common.stage_heating_eirs = Some(vec![0.33, 0.33, 0.33]);
    typed.defrost.control = crate::DefrostControl::Disabled;
    typed.common.plf_cd = Some(0.05);
    typed.hp_lockout_temp_c = Some(-40.0);
    cfg = EquipmentConfig::from_typed(
        "dynamic root ordering HP".to_string(),
        "ASHP Heater".to_string(),
        typed,
    )
    .unwrap();
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[1,0,0,0,0,0],[1,0,0,0,0,0]]".into(),
    );
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), true.into());
    let env = dynamic_heater_env(18.0, -25.0, 5.0);
    let served_at = |bracket: usize, speed_frac: f64| {
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context(0.2));
        let step_defrost = eq.core.step_defrost(&env, 900.0);
        eq.core
            .dynamic_hp_full_served_w(&env, step_defrost, bracket, speed_frac)
            .unwrap()
            .expect("dynamic full-load delivery")
    };

    let low = served_at(0, 0.0);
    let mid = served_at(0, 0.2);
    let high = served_at(0, 1.0);
    assert!(
        (mid - low).signum() != (high - mid).signum(),
        "the fixture must put an extremum inside the bracket: low={low}, mid={mid}, high={high}"
    );
    let request = low + 0.5 * (mid - low);
    let mut solved = ASHPHeater::new(cfg.clone());
    solved.init(&cfg, &env).unwrap();
    solved.set_duct_step_context(balanced_context(0.2));
    solved
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request,
            degraded: false,
        })
        .unwrap();
    assert_eq!(solved.update_control(&env), OperatingMode::HeatingHP);
    let selected_bracket = solved.core.hvac.runtime.last_speed_index;
    let selected = solved.core.hvac.runtime.last_speed_frac;

    let mut first_root = None;
    'brackets: for bracket in 0..2 {
        let mut previous_x = 0.0;
        let mut previous_y = served_at(bracket, 0.0) - request;
        for index in 1..=1_000 {
            let x = index as f64 / 1_000.0;
            let y = served_at(bracket, x) - request;
            if previous_y * y <= 0.0 {
                first_root = Some((
                    bracket,
                    previous_x + (x - previous_x) * previous_y.abs() / (previous_y.abs() + y.abs()),
                ));
                break 'brackets;
            }
            previous_x = x;
            previous_y = y;
        }
    }
    let (expected_bracket, expected_frac) =
        first_root.expect("the request must cross the non-monotonic response");
    assert!(
        selected_bracket == expected_bracket && (selected - expected_frac).abs() < 0.01,
        "the inverse must select the lowest root bracket {expected_bracket} frac {expected_frac}, not bracket {selected_bracket} frac {selected}; low={low}, mid={mid}, high={high}, request={request}"
    );
}

#[test]
fn dynamic_heating_restore_clears_duct_context_and_infiltration() {
    let cfg = dynamic_heater_config(8_000.0, 0.0, 300.0, 30.0, 12.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, -5.0, 5.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert_ne!(eq.telemetry().get(tk::DUCT_INFILTRATION_W), Some(0.0));
    let checkpoint = eq.save_state().unwrap();

    eq.load_state(&checkpoint).unwrap();

    assert_eq!(
        eq.telemetry().get(tk::DUCT_INFILTRATION_W),
        Some(0.0),
        "restore must not publish the replaced run's duct infiltration"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let err = eq
        .step(
            &env,
            Duration::from_secs(900),
            &mut PortSlots::from_declarations(eq.ports()),
        )
        .expect_err("a restored dynamic unit must require freshly prepared duct airflow");
    assert!(
        err.to_string().contains("DuctStepContext"),
        "the failure must request a fresh duct context, got {err}"
    );
}

#[test]
fn dynamic_forced_combined_mode_suppresses_unneeded_backup() {
    const REQUEST_W: f64 = 4_000.0;
    let cfg = dynamic_heater_config(8_000.0, 8_000.0, 0.0, 100.0, 10.0, 0.05, 0.03);
    let env = dynamic_heater_env(18.0, 8.0, 50.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHPAndER,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    assert_eq!(
        eq.telemetry().get(tk::ER_CAPACITY_W),
        Some(0.0),
        "forced combined mode still fills only the residual after dynamic duct delivery"
    );
    let (served, _) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-4,
        "unneeded backup must not overshoot the request: {served} W"
    );
}

#[test]
fn dynamic_heating_inverse_matches_committing_forward_when_plf_max_below_one() {
    const REQUEST_W: f64 = 1_500.0;
    let base = dynamic_heater_config(8_000.0, 0.0, 200.0, 40.0, 15.0, 0.15, 0.05);
    let cfg = dynamic_heater_config_with(base, "plf_max_below_one_hp", |typed| {
        typed.common.plf_cd = Some(0.0);
        typed.common.plf_min = Some(0.70);
        typed.common.plf_max = Some(0.85);
        typed.defrost.control = crate::DefrostControl::Disabled;
    });
    let env = dynamic_heater_env(20.0, -15.0, 2.0);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context(0.03));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let (served, _) = served_and_duct(&ports);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "committing dynamic heating step must deliver requested {REQUEST_W} W when plf_max < 1.0, \
         got {served} W (fast-path unity-cycle mismatch)"
    );
}

#[test]
fn dynamic_heating_inverse_selects_smallest_root_across_clamped_plf_extrema() {
    let base = dynamic_heater_config(5_000.0, 0.0, 100.0, 25.0, 10.0, 0.20, 0.0);
    let cfg = dynamic_heater_config_with(base, "clamped_plf_extrema_hp", |typed| {
        typed.common.duct.airflow_m3_s_per_w = Some(0.457 / 5_000.0);
        typed.common.eir_plr_coefficients = Some("[[0.75, 0.25, 0.0]]".to_string());
        typed.common.plf_min = Some(0.50);
        typed.common.plf_max = Some(0.86);
        typed.defrost.control = crate::DefrostControl::Disabled;
        typed.hp_lockout_temp_c = Some(-40.0);
    });
    let env = dynamic_heater_env(20.0, -25.0, 0.0);
    let context = balanced_context(0.15);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(context);

    // Confirm on the committing forward model that the response has an interior
    // local peak and runtime-saturation valley strictly inside (0.75, 0.875) so
    // a near-peak request has a smallest admissible root below the valley.
    let DynamicDuctResolution::Dynamic {
        stage,
        conditions,
        context: resolved_ctx,
    } = eq
        .core
        .hvac
        .resolve_dynamic_duct_at_capacity(&env, 5_000.0)
        .unwrap()
    else {
        panic!("expected dynamic duct resolution");
    };
    let forward_served = |plr: f64| -> f64 {
        let plf = eq.core.hvac.part_load_factor_at(plr, 0);
        let runtime = (plr / plf).clamp(0.0, 1.0);
        let op = hares_physics::duct_model::DuctOperation {
            part_load_ratio: plr,
            runtime_fraction: runtime,
            airstream_sensible_w: plr * (5_000.0 + 100.0),
            airstream_latent_w: 0.0,
            on_cycle_sensible_w: 5_000.0 + 100.0,
        };
        stage
            .forward(&conditions, Some(&resolved_ctx), &op)
            .unwrap()
            .served_sensible_w
    };
    let mut peak = (0.0_f64, f64::NEG_INFINITY);
    for i in 750..=855 {
        let plr = i as f64 / 1_000.0;
        let y = forward_served(plr);
        if y > peak.1 {
            peak = (plr, y);
        }
    }
    let valley_plr = 0.86;
    let valley_y = forward_served(valley_plr);
    assert!(
        peak.0 > 0.75 && peak.0 < valley_plr && peak.1 > valley_y + 1.0,
        "fixture must place an interior peak before the runtime-saturation kink at {valley_plr}: \
         peak={peak:?}, valley=({valley_plr}, {valley_y})"
    );

    let request_w = 0.85 * peak.1 + 0.15 * valley_y;
    // Find the true smallest admissible root below the peak.
    let mut expected_root = None;
    let mut prev_x = 0.0;
    let mut prev_y = forward_served(0.0) - request_w;
    for i in 1..=860 {
        let x = i as f64 / 1_000.0;
        let y = forward_served(x) - request_w;
        if prev_y <= 0.0 && y >= 0.0 {
            expected_root = Some(prev_x + (x - prev_x) * (-prev_y) / (y - prev_y));
            break;
        }
        prev_x = x;
        prev_y = y;
    }
    let expected_plr = expected_root.expect("smallest admissible root below peak must exist");
    assert!(
        expected_plr < peak.0,
        "smallest root {expected_plr} must lie below the local peak {}",
        peak.0
    );

    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: request_w,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let actual_plr = eq
        .telemetry()
        .get(tk::PART_LOAD_RATIO)
        .expect("part_load_ratio telemetry");
    assert!(
        (actual_plr - expected_plr).abs() < 1e-3,
        "dynamic heating inverse must select the smallest admissible root near PLR={expected_plr:.4} \
         (below the interior peak at {:.4}), not jump across the missed extremum to PLR={actual_plr:.4}",
        peak.0
    );
}
