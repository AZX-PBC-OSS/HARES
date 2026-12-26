//! Behavioral coverage of dynamic-ducted cooling.

use std::time::Duration;

use crate::hvac::duct_distribution::{DynamicDuctBase, DynamicDuctResolution};
use chrono::Duration as ChronoDuration;
use hares_physics::duct_model::{DuctOperation, DuctStepContext, MechanicalVentilationDirection};
use hares_types::{
    ControlSignal, EnvironmentState, OperatingMode, PortSlots, ThermalCategory, ZoneId,
    telemetry_keys as tk,
};

use super::super::{AirConditioner, RoomAC, typed_ac_test_config};
use super::{
    CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig, HvacSetpointConfig,
    make_env,
};

fn dynamic_duct_config(duct_zone_id: Option<u16>, dse_cool: Option<f64>) -> DuctConfig {
    DuctConfig {
        dse_cool,
        duct_zone_id,
        duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
        duct_house_volume_m3: Some(500.0),
        duct_supply_leakage_frac: Some(0.05),
        duct_return_leakage_frac: Some(0.03),
        duct_supply_ua_w_k: Some(25.0),
        duct_return_ua_w_k: Some(12.0),
        duct_supply_area_m2: Some(20.0),
        duct_return_area_m2: Some(10.0),
        duct_supply_r_m2_k_w: Some(1.0),
        duct_return_r_m2_k_w: Some(1.0),
        ..DuctConfig::default()
    }
}

fn dynamic_ac_config_with(
    mutator: impl FnOnce(&mut CentralAirConditionerConfig),
) -> EquipmentConfig {
    let mut typed = typed_ac_test_config(0.33)
        .typed::<CentralAirConditionerConfig>()
        .unwrap();
    typed.duct = dynamic_duct_config(Some(2), None);
    typed.capacity_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
    typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
    typed.fan_power_w = Some(300.0);
    typed.startup_cd = Some(0.0);
    typed.hysteresis_c = Some(1.0);
    typed.shr = Some(0.75);
    mutator(&mut typed);
    EquipmentConfig::from_typed(
        "dynamic AC".to_string(),
        "Air Conditioner".to_string(),
        typed,
    )
    .unwrap()
}

fn dynamic_env() -> EnvironmentState {
    let mut env = make_env(27.0, 900);
    env.weather.outdoor_temp_c = 38.0;
    env.weather.outdoor_humidity_ratio = 0.014;
    env.zones.push(hares_types::ZoneState {
        id: ZoneId(2),
        temperature_c: 30.0,
        humidity_ratio: 0.006,
        volume_m3: 80.0,
    });
    env
}

fn balanced_context() -> DuctStepContext {
    DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.02,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: MechanicalVentilationDirection::Balanced,
    }
}

fn zone_sensible(ports: &PortSlots, zone: ZoneId, category: ThermalCategory) -> f64 {
    ports
        .thermal
        .iter()
        .find(|item| item.zone == zone)
        .map(|item| item.sensible_for_category(category))
        .unwrap_or(0.0)
}

fn zone_latent(ports: &PortSlots, zone: ZoneId, category: ThermalCategory) -> f64 {
    ports
        .thermal
        .iter()
        .find(|item| item.zone == zone)
        .map(|item| item.latent_for_category(category))
        .unwrap_or(0.0)
}

#[test]
fn dynamic_single_speed_ideal_cooling_closes_net_sensible_request() {
    const REQUEST_W: f64 = -4_500.0;
    let cfg = dynamic_ac_config_with(|_| {});
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());

    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(
        eq.ideal_capacity_has_delivery(&env, 24.0, REQUEST_W),
        "the deliverable dynamic request must report delivery"
    );
    assert!(
        eq.core.coil_delivers_cooling(&env),
        "the reachable dynamic coil must pass the live forward delivery predicate"
    );
    let empty = PortSlots::from_declarations(eq.ports());
    assert!(
        empty.thermal.iter().any(|item| item.zone == ZoneId(2)),
        "dynamic cooling must declare the duct-zone thermal port"
    );
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-4,
        "served net sensible {served} must close the {REQUEST_W} W request"
    );
    let duct_sensible = zone_sensible(&ports, ZoneId(2), ThermalCategory::DuctLoss);
    let duct_latent = zone_latent(&ports, ZoneId(2), ThermalCategory::DuctLoss);
    assert!(
        duct_sensible != 0.0 || duct_latent != 0.0,
        "the physical duct-zone gain must be deposited"
    );
    let port_total: f64 = ports
        .thermal
        .iter()
        .map(|item| {
            item.sensible_for_category(ThermalCategory::HvacCooling)
                + item.latent_for_category(ThermalCategory::HvacCooling)
        })
        .sum();
    let thermal = eq.core_output().flows.thermal_output_w.unwrap();
    assert!(
        (thermal - port_total).abs() < 1e-6,
        "core thermal output {thermal} must match served HvacCooling {port_total}"
    );
    let duct_loss = eq.telemetry().get(tk::DUCT_LOSS_W).unwrap();
    assert!(
        duct_loss.is_finite() && duct_loss > 0.0,
        "hot-crawlspace duct gain must report positive duct loss telemetry, got {duct_loss}"
    );
    let infiltration = eq.telemetry().get(tk::DUCT_INFILTRATION_W).unwrap();
    assert!(
        infiltration.is_finite() && infiltration > 0.0,
        "outdoor-hot infiltration must report positive sensible gain, got {infiltration}"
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

fn stage_ladder_config(
    mode: crate::hvac::speed_control::SpeedControlMode,
    capacities_w: &[f64],
    shrs: &[f64],
    fan_power_w: f64,
) -> EquipmentConfig {
    dynamic_ac_config_with(|typed| {
        typed.speed_control_mode = Some(mode);
        typed.number_of_speeds = capacities_w.len() as u8;
        typed.capacity_w = *capacities_w.last().unwrap();
        typed.stage_capacities_w = Some(capacities_w.to_vec());
        typed.stage_eirs = Some(vec![0.25; capacities_w.len()]);
        typed.stage_shrs = Some(shrs.to_vec());
        typed.fan_power_w = Some(fan_power_w);
        typed.startup_cd = Some(0.0);
        typed.hysteresis_c = Some(1.0);
        let curves = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; capacities_w.len()];
        typed.capacity_biquadratic_coeffs = Some(serde_json::to_string(&curves).unwrap());
        typed.eir_biquadratic_coeffs = Some(serde_json::to_string(&curves).unwrap());
    })
}

fn run_dynamic_request(
    cfg: &EquipmentConfig,
    env: &EnvironmentState,
    request_w: f64,
) -> (AirConditioner, PortSlots, PortSlots) {
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(cfg, env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: request_w,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(env), OperatingMode::Cooling);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(env, Duration::from_secs(900), &mut ports).unwrap();
    (eq, empty, ports)
}

#[test]
fn dynamic_discrete_multi_stage_closes_interior_extensive_bracket() {
    const RATED_W: f64 = 8_000.0;
    const FAN_TOP_W: f64 = 300.0;
    const REQUEST_W: f64 = -4_200.0;
    let capacities = [2_000.0, 4_000.0, 6_000.0, 8_000.0];
    let shrs = [0.82, 0.78, 0.75, 0.72];
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::MultiSpeedInterpolated,
        &capacities,
        &shrs,
        FAN_TOP_W,
    );
    let env = dynamic_env();
    let (eq, empty, ports) = run_dynamic_request(&cfg, &env, REQUEST_W);
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "served {served} must close the {REQUEST_W} W dynamic request"
    );
    let speed_index = eq.telemetry().get(tk::SPEED_INDEX).unwrap() as usize;
    let speed_frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap();
    assert!(
        speed_index < capacities.len() - 1 && speed_frac > 0.0 && speed_frac < 1.0,
        "request must land inside a discrete bracket, got index {speed_index} frac {speed_frac}"
    );
    let coil_total = eq.telemetry().get(tk::COIL_SENSIBLE_COOLING_W).unwrap()
        + eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap();
    let blended_capacity =
        (1.0 - speed_frac) * capacities[speed_index] + speed_frac * capacities[speed_index + 1];
    assert!(
        (coil_total - blended_capacity).abs() < 1e-4,
        "discrete extensive time-share must blend stage capacities: expected {blended_capacity}, got {coil_total}"
    );
    let stage_fan = |cap_w: f64| {
        let ratio = cap_w / RATED_W;
        FAN_TOP_W * ratio * ratio * ratio
    };
    let expected_fan = (1.0 - speed_frac) * stage_fan(capacities[speed_index])
        + speed_frac * stage_fan(capacities[speed_index + 1]);
    let fan_kw = eq.telemetry().get(tk::FAN_KW).unwrap();
    assert!(
        (fan_kw - expected_fan).abs() < 1e-6,
        "discrete bracket fan must blend stage cubic blower powers: expected {expected_fan}, got {fan_kw}"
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
fn dynamic_variable_speed_bracket_solves_interior_flow_varying_closure() {
    const RATED_W: f64 = 8_000.0;
    const FAN_TOP_W: f64 = 300.0;
    const REQUEST_W: f64 = -4_200.0;
    let capacities = [2_000.0, 4_000.0, 6_200.0, 8_000.0];
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &capacities,
        &[0.75; 4],
        FAN_TOP_W,
    );
    let env = dynamic_env();
    let (eq, empty, ports) = run_dynamic_request(&cfg, &env, REQUEST_W);
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "served {served} must close the {REQUEST_W} W dynamic request"
    );
    let speed_index = eq.telemetry().get(tk::SPEED_INDEX).unwrap() as usize;
    let speed_frac = eq.telemetry().get(tk::SPEED_FRAC).unwrap();
    assert!(
        speed_index < capacities.len() - 1 && speed_frac > 0.0 && speed_frac < 1.0,
        "variable-speed request must interpolate inside a bracket, got {speed_index} {speed_frac}"
    );
    let coil_total = eq.telemetry().get(tk::COIL_SENSIBLE_COOLING_W).unwrap()
        + eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap();
    let blended_capacity =
        (1.0 - speed_frac) * capacities[speed_index] + speed_frac * capacities[speed_index + 1];
    assert!(
        (coil_total - blended_capacity).abs() < 1e-4,
        "variable bracket coil capacity must equal the blended stage capacity: {coil_total} vs {blended_capacity}"
    );
    let stage_fan = |cap_w: f64| {
        let ratio = cap_w / RATED_W;
        FAN_TOP_W * ratio * ratio * ratio
    };
    let expected_fan = (1.0 - speed_frac) * stage_fan(capacities[speed_index])
        + speed_frac * stage_fan(capacities[speed_index + 1]);
    let fan_kw = eq.telemetry().get(tk::FAN_KW).unwrap();
    assert!(
        (fan_kw - expected_fan).abs() < 1e-6,
        "variable bracket fan must blend stage cubic blower powers: expected {expected_fan}, got {fan_kw}"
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
fn dynamic_variable_speed_closes_below_stage_zero_cycling_request() {
    const REQUEST_W: f64 = -800.0;
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
        &[0.75; 4],
        300.0,
    );
    let env = dynamic_env();
    let (eq, _, ports) = run_dynamic_request(&cfg, &env, REQUEST_W);
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "cycling served {served} must close the {REQUEST_W} W dynamic request"
    );
    let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
    assert!(
        plr > 0.0 && plr < 1.0,
        "below-stage-zero request must cycle the low stage, got plr {plr}"
    );
}

#[test]
fn dynamic_variable_speed_closes_with_economizer_credit() {
    const REQUEST_W: f64 = -4_200.0;
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
        &[0.75; 4],
        300.0,
    );
    let mut typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
    typed.economizer = Some(crate::hvac::oa_damper::EconomizerConfig {
        changeover_setpoint_c: 20.0,
        damper: crate::hvac::oa_damper::OaDamperConfig {
            minimum_oa_flow_m3_s: 0.02,
            design_oa_flow_m3_s: 0.2,
            max_oa_dew_point_c: None,
            min_oa_temp_c: None,
        },
    });
    let cfg = EquipmentConfig::from_typed(
        "dynamic economizer AC".to_string(),
        "Air Conditioner".to_string(),
        typed,
    )
    .unwrap();
    let mut env = dynamic_env();
    env.weather.outdoor_temp_c = 15.0;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "the prepared preview must use this step's economizer opening"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert!(eq.ideal_capacity_has_delivery(&env, 24.0, REQUEST_W));
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "economizer-composed dynamic delivery {served} must close {REQUEST_W} W"
    );
    assert!(
        eq.telemetry()
            .get(tk::ECONOMIZER_FREE_COOLING_W)
            .unwrap_or(0.0)
            > 0.0,
        "the fixture must apply outdoor-air free cooling"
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
fn dynamic_prepared_preview_uses_current_economizer_opening() {
    let cfg = dynamic_ac_config_with(|typed| {
        typed.fan_power_w = Some(3_760.0);
        typed.economizer = Some(crate::hvac::oa_damper::EconomizerConfig {
            changeover_setpoint_c: 20.0,
            damper: crate::hvac::oa_damper::OaDamperConfig {
                minimum_oa_flow_m3_s: 0.01,
                design_oa_flow_m3_s: 0.1,
                max_oa_dew_point_c: None,
                min_oa_temp_c: None,
            },
        });
    });
    let mut env = dynamic_env();
    env.weather.outdoor_temp_c = 9.0;
    env.zones[0].humidity_ratio = 0.020;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.core.coil_ao_by_stage = vec![0.15];
    eq.set_duct_step_context(balanced_context());
    eq.prepare_control(&env);
    let reachable = eq
        .core
        .evaluate_ideal_cooling_preview(&env, super::super::IdealCoolingPreview::Reachability)
        .unwrap();
    assert!(
        reachable.max_net_sensible_w > 0.0,
        "fixture must have positive free-cooling delivery, got {}",
        reachable.max_net_sensible_w
    );
    assert!(
        eq.preview_hvac_call(&env),
        "a fan-overcome coil must preview the current free-cooling opening"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -20.0,
        degraded: false,
    })
    .unwrap();
    assert!(eq.ideal_capacity_has_delivery(&env, 24.0, -20.0));
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert!(
        zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling) < 0.0,
        "the committing step must deliver the previewed free cooling"
    );
}

#[test]
fn dynamic_cooling_restore_requires_fresh_duct_context() {
    let cfg = dynamic_ac_config_with(|_| {});
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    let checkpoint = eq.save_state().unwrap();

    eq.load_state(&checkpoint).unwrap();

    assert!(
        !eq.core.hvac.duct_step_context_received,
        "restore must clear the replaced run's duct airflow context"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -1_000.0,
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
        .expect_err("a restored dynamic unit must not step with stale duct airflow");
    assert!(
        err.to_string().contains("DuctStepContext"),
        "the failure must request a freshly prepared context, got {err}"
    );
}

#[test]
fn dynamic_variable_speed_capacity_limit_preserves_attainable_request() {
    const REQUEST_W: f64 = -2_500.0;
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
        &[0.75; 4],
        300.0,
    );
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
        .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(eq.ideal_capacity_has_delivery(&env, 24.0, REQUEST_W));
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "capacity-limited dynamic delivery {served} must close the attainable {REQUEST_W} W request"
    );
    let coil_total = eq.telemetry().get(tk::COIL_SENSIBLE_COOLING_W).unwrap()
        + eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap();
    assert!(
        coil_total <= 4_000.0 + 1e-6,
        "the 50% ladder cap must bound coil capacity, got {coil_total} W"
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
fn dynamic_preview_and_commit_share_one_ideal_stage_cache_and_startup_advance() {
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
        &[0.75; 4],
        300.0,
    );
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -4_200.0,
        degraded: false,
    })
    .unwrap();
    let _ = super::super::take_ideal_stage_evaluations();
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(eq.ideal_capacity_has_delivery(&env, 24.0, -4_200.0));
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert_eq!(
        super::super::take_ideal_stage_evaluations(),
        1,
        "previews and commit must share one psychrometric/coil stage ladder evaluation"
    );
}

#[test]
fn dynamic_duct_loss_inversion_holds_off_cooling_delivery() {
    let cfg = dynamic_ac_config_with(|typed| {
        typed.capacity_w = 3_000.0;
        typed.fan_power_w = Some(300.0);
        typed.shr = Some(0.75);
        typed.duct.duct_supply_ua_w_k = Some(80.0);
        typed.duct.duct_return_ua_w_k = Some(40.0);
    });
    let mut env = dynamic_env();
    env.zones[1].temperature_c = 60.0;
    env.weather.outdoor_temp_c = 45.0;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(DuctStepContext {
        raw_infiltration_m3_s: 0.5,
        mechanical_supply_m3_s: 0.02,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: MechanicalVentilationDirection::Balanced,
    });
    env.time_res = ChronoDuration::seconds(60);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -500.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(
        !eq.core.coil_delivers_cooling(&env),
        "duct and infiltration gains that invert net cooling must fail the delivery predicate"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 24.0, -500.0),
        "ideal delivery predicate must fail closed on a net-inverted dynamic step"
    );
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    let served_sensible = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    let served_latent = zone_latent(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    let duct_loss = zone_sensible(&ports, ZoneId(2), ThermalCategory::DuctLoss);
    assert_eq!(served_sensible, 0.0);
    assert_eq!(served_latent, 0.0);
    assert_eq!(duct_loss, 0.0);
    assert_eq!(
        eq.core_output().flows.thermal_output_w,
        Some(0.0),
        "held-off dynamic step must report zero net thermal delivery"
    );
    assert_eq!(eq.core.run_time_s, 0.0);
    assert_eq!(eq.core.cycle_on_steps, 0);
    assert_eq!(eq.core.hvac.runtime.time_at_current_speed_s, 0.0);

    // Ideal mode evaluates the same live forward model for its delivery
    // predicate and holds off when duct gains invert the net sensible result.
    let mut ideal_env = dynamic_env();
    ideal_env.zones[1].temperature_c = 60.0;
    ideal_env.weather.outdoor_temp_c = 45.0;
    let mut ideal_eq = AirConditioner::new(cfg.clone());
    ideal_eq.init(&cfg, &ideal_env).unwrap();
    ideal_eq.set_duct_step_context(DuctStepContext {
        raw_infiltration_m3_s: 0.5,
        mechanical_supply_m3_s: 0.02,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: MechanicalVentilationDirection::Balanced,
    });
    ideal_eq
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -500.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(ideal_eq.update_control(&ideal_env), OperatingMode::Cooling);
    assert!(
        !ideal_eq.core.coil_delivers_cooling(&ideal_env),
        "ideal reachability must fail closed on a duct-inverted step"
    );
    assert!(
        !ideal_eq.ideal_capacity_has_delivery(&ideal_env, 24.0, -500.0),
        "ideal capacity predicate must fail closed on a duct-inverted step"
    );
}

#[test]
fn dynamic_zero_and_wrong_sign_requests_hold_off_all_duct_flows() {
    let cfg = dynamic_ac_config_with(|_| {});
    let mut env = dynamic_env();
    env.time_res = ChronoDuration::seconds(60);

    for (label, request_w) in [("zero", 0.0), ("wrong sign", 1_000.0)] {
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        for (zone, category) in [
            (ZoneId(1), ThermalCategory::HvacCooling),
            (ZoneId(2), ThermalCategory::DuctLoss),
        ] {
            assert_eq!(
                zone_sensible(&ports, zone, category),
                0.0,
                "{label}: zone {zone:?} must receive no sensible {category:?} flow"
            );
            assert_eq!(
                zone_latent(&ports, zone, category),
                0.0,
                "{label}: zone {zone:?} must receive no latent {category:?} flow"
            );
        }
        assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
        assert_eq!(eq.core.run_time_s, 0.0);
        assert_eq!(eq.core.cycle_on_steps, 0);
        assert_eq!(eq.core.hvac.runtime.time_at_current_speed_s, 0.0);
    }
}

#[test]
fn dynamic_no_solution_hold_off_restores_off_step_bookkeeping() {
    let cfg = dynamic_ac_config_with(|typed| {
        // A valid capacity curve clamps to zero at 45 C, so no operating
        // point can deliver net sensible cooling at this realistic hot-weather
        // extrapolation boundary.
        typed.capacity_biquadratic_coeffs = Some("[[2,0,0,-0.05,0,0]]".to_string());
        typed.economizer = Some(crate::hvac::oa_damper::EconomizerConfig {
            changeover_setpoint_c: 50.0,
            damper: crate::hvac::oa_damper::OaDamperConfig {
                minimum_oa_flow_m3_s: 1.0e-6,
                design_oa_flow_m3_s: 1.0e-2,
                max_oa_dew_point_c: None,
                min_oa_temp_c: None,
            },
        });
    });
    let mut env = dynamic_env();
    env.time_res = ChronoDuration::seconds(60);
    env.weather.outdoor_temp_c = 45.0;
    let unknown_direction = DuctStepContext {
        mechanical_supply_m3_s: 0.0,
        mechanical_exhaust_m3_s: 0.0,
        mechanical_direction: MechanicalVentilationDirection::Unknown,
        ..balanced_context()
    };

    for (label, context) in [
        ("fallback", unknown_direction),
        ("live", balanced_context()),
    ] {
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(context);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -500.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        assert_eq!(eq.core.damper_position_fraction, 1.0);
        let minimum_damper = eq
            .core
            .economizer
            .as_ref()
            .unwrap()
            .minimum_position_fraction;
        assert!(!eq.ideal_capacity_has_delivery(&env, 24.0, -500.0));
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling),
            0.0,
            "{label}: an unattainable request must deliver no sensible cooling"
        );
        assert_eq!(
            zone_latent(&ports, ZoneId(1), ThermalCategory::HvacCooling),
            0.0,
            "{label}: an unattainable request must deliver no latent cooling"
        );
        assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
        assert_eq!(eq.core.run_time_s, 0.0, "{label}: runtime must stay off");
        assert_eq!(
            eq.core.cycle_on_steps, 0,
            "{label}: on-cycles must stay off"
        );
        assert_eq!(eq.core.hvac.runtime.time_at_current_speed_s, 0.0);
        assert_eq!(
            eq.core.damper_position_fraction, minimum_damper,
            "{label}: an off step must rest the economizer at its IAQ minimum"
        );
    }
}

#[test]
fn dynamic_cooling_fails_closed_on_missing_context_and_invalid_stage_bypass() {
    let valid = dynamic_ac_config_with(|_| {});
    let mut env = dynamic_env();
    let mut eq = AirConditioner::new(valid.clone());
    eq.init(&valid, &env).unwrap();
    env.time_res = ChronoDuration::seconds(60);
    eq.update_control(&env);
    let mut ports = PortSlots::from_declarations(eq.ports());
    let err = eq
        .step(&env, Duration::from_secs(60), &mut ports)
        .expect_err("a dynamic cooling step without DuctStepContext must fail closed");
    assert!(
        err.to_string().contains("DuctStepContext"),
        "missing context error must name DuctStepContext, got {err}"
    );

    let bad = dynamic_ac_config_with(|typed| {
        typed.duct.duct_supply_leakage_frac = Some(0.99);
        typed.duct.duct_supply_ua_w_k = Some(1_000.0);
    });
    let mut bad_eq = AirConditioner::new(bad.clone());
    let err = bad_eq
        .init(&bad, &env)
        .expect_err("f_s >= B_s must fail closed at dynamic init");
    assert!(
        err.to_string().contains("k = B_s - f_s"),
        "bypass violation error must name k = B_s - f_s, got {err}"
    );
}

#[test]
fn dynamic_unknown_direction_falls_back_to_corrected_static_split() {
    let cfg = dynamic_ac_config_with(|_| {});
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.0,
        mechanical_exhaust_m3_s: 0.0,
        mechanical_direction: MechanicalVentilationDirection::Unknown,
    });
    let served_fraction = match eq.core.hvac.resolve_dynamic_duct_base(&env).unwrap() {
        DynamicDuctBase::StaticFallback {
            served_fraction, ..
        } => served_fraction,
        DynamicDuctBase::Dynamic(_) => {
            panic!("unknown direction must select the static fallback")
        }
    };
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    let latent = zone_latent(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    let duct = zone_sensible(&ports, ZoneId(2), ThermalCategory::DuctLoss);
    assert!(
        served < 0.0 && duct < 0.0,
        "unknown-direction fallback must distribute through the corrected static split, got served {served}, duct {duct}"
    );
    let expected_loss = -(served + latent) * (1.0 / served_fraction - 1.0);
    let actual_loss = eq.telemetry().get(tk::DUCT_LOSS_W).unwrap();
    assert!(
        (actual_loss - expected_loss).abs() < 1e-3,
        "duct_loss_w must be pre-duct airstream output minus net conditioned delivery: \
         expected {expected_loss} W, got {actual_loss} W"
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
fn static_fallback_latent_delivery_conserves_duct_zone_moisture() {
    let cfg = tier_ac_config(static_ashrae_duct_config(Some(2)));
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    assert!(!eq.core.hvac.dynamic_ducts_active());
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let duct_latent = zone_latent(&ports, ZoneId(2), ThermalCategory::DuctLoss);
    assert!(
        duct_latent < 0.0,
        "the fixture must deposit duct-zone latent heat"
    );
    let duct_moisture = ports
        .humidity
        .iter()
        .find(|item| item.zone == ZoneId(2))
        .map(|item| item.moisture_mass_flow_kg_s)
        .unwrap_or(0.0);
    let expected = duct_latent / hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;
    assert!(
        (duct_moisture - expected).abs() < 1e-15,
        "duct-zone moisture {duct_moisture} kg/s must match latent heat {duct_latent} W ({expected} kg/s)"
    );
}

#[test]
fn dynamic_cooling_checkpoint_round_trip_matches_continuous_step() {
    assert_eq!(
        super::super::AC_CHECKPOINT_VERSION,
        10,
        "dynamic cooling must keep the AC checkpoint version"
    );
    let cfg = dynamic_ac_config_with(|_| {});
    let env = dynamic_env();
    let mut continuous = AirConditioner::new(cfg.clone());
    continuous.init(&cfg, &env).unwrap();
    continuous.set_duct_step_context(balanced_context());
    continuous
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -4_500.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(continuous.update_control(&env), OperatingMode::Cooling);
    let mut continuous_ports = PortSlots::from_declarations(continuous.ports());
    continuous
        .step(&env, Duration::from_secs(900), &mut continuous_ports)
        .unwrap();

    let blob = continuous.save_state().unwrap();
    let mut restored = AirConditioner::new(cfg.clone());
    restored.init(&cfg, &env).unwrap();
    restored.load_state(&blob).unwrap();
    restored.set_duct_step_context(balanced_context());
    restored
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -4_500.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(restored.update_control(&env), OperatingMode::Cooling);
    let mut restored_ports = PortSlots::from_declarations(restored.ports());
    restored
        .step(&env, Duration::from_secs(900), &mut restored_ports)
        .unwrap();
    for key in [
        tk::SENSIBLE_COOLING_W,
        tk::LATENT_COOLING_W,
        tk::DUCT_LOSS_W,
        tk::DUCT_INFILTRATION_W,
        tk::ELECTRIC_KW,
        tk::PART_LOAD_RATIO,
    ] {
        assert_eq!(
            continuous.telemetry().get(key).map(f64::to_bits),
            restored.telemetry().get(key).map(f64::to_bits),
            "{key} must resume bitwise on the first post-restore step"
        );
    }
    assert_eq!(
        zone_sensible(&continuous_ports, ZoneId(1), ThermalCategory::HvacCooling).to_bits(),
        zone_sensible(&restored_ports, ZoneId(1), ThermalCategory::HvacCooling).to_bits(),
    );
    assert_eq!(
        zone_sensible(&continuous_ports, ZoneId(2), ThermalCategory::DuctLoss).to_bits(),
        zone_sensible(&restored_ports, ZoneId(2), ThermalCategory::DuctLoss).to_bits(),
    );
}

fn static_ashrae_duct_config(duct_zone_id: Option<u16>) -> DuctConfig {
    DuctConfig {
        duct_zone_id,
        duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
        duct_house_volume_m3: Some(500.0),
        duct_supply_leakage_frac: Some(0.05),
        duct_return_leakage_frac: Some(0.03),
        duct_supply_area_m2: Some(20.0),
        duct_return_area_m2: Some(10.0),
        duct_supply_r_m2_k_w: Some(1.0),
        duct_return_r_m2_k_w: Some(1.0),
        ..DuctConfig::default()
    }
}

fn tier_ac_config(duct: DuctConfig) -> EquipmentConfig {
    dynamic_ac_config_with(|typed| typed.duct = duct)
}

#[test]
fn air_conditioner_duct_distribution_follows_all_four_precedence_tiers() {
    let env = dynamic_env();
    // Tier 1: explicit dse_cool discards losses outdoors for both duct-zone
    // spellings, even when complete dynamic geometry is present.
    for duct_zone_id in [Some(2), None] {
        let mut duct = dynamic_duct_config(duct_zone_id, Some(0.8));
        if duct_zone_id.is_none() {
            duct.duct_zone_type = None;
        }
        let cfg = tier_ac_config(duct);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        assert!(!eq.core.hvac.dynamic_ducts_active());
        assert!((eq.core.hvac.effective_duct_dse() - 0.8).abs() < 1e-12);
        eq.set_duct_step_context(balanced_context());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -4_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            (zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling) + 4_000.0).abs() < 1e-3
        );
        assert_eq!(
            zone_sensible(&ports, ZoneId(2), ThermalCategory::DuctLoss),
            0.0,
            "Tier 1 explicit dse_cool must contribute zero duct-zone DuctLoss for {duct_zone_id:?}"
        );
    }

    // Tier 2: complete geometry without an explicit override runs dynamic.
    let cfg = tier_ac_config(dynamic_duct_config(Some(2), None));
    let mut dynamic = AirConditioner::new(cfg.clone());
    dynamic.init(&cfg, &env).unwrap();
    assert!(dynamic.core.hvac.dynamic_ducts_active());

    // Tier 3: corrected static ASHRAE 152 for complete static geometry with
    // no dynamic UA fields; a modeled zone splits duct loss out and an
    // unmodeled one discards the remainder outdoors.
    let cfg = tier_ac_config(static_ashrae_duct_config(Some(2)));
    let mut already_modeled = AirConditioner::new(cfg.clone());
    already_modeled.init(&cfg, &env).unwrap();
    assert!(!already_modeled.core.hvac.dynamic_ducts_active());
    let dse = already_modeled.core.hvac.effective_duct_dse();
    assert!(
        dse > 0.0 && dse < 1.0,
        "Tier 3 DSE must be interior, got {dse}"
    );
    already_modeled.set_duct_step_context(balanced_context());
    let mut ports = PortSlots::from_declarations(already_modeled.ports());
    already_modeled.update_control(&env);
    already_modeled
        .step(&env, Duration::from_secs(900), &mut ports)
        .unwrap();
    assert!(
        zone_sensible(&ports, ZoneId(2), ThermalCategory::DuctLoss) < 0.0,
        "Tier 3 AlreadyModeled must deposit the duct-zone loss"
    );

    let cfg = tier_ac_config(static_ashrae_duct_config(None));
    let mut credit = AirConditioner::new(cfg.clone());
    credit.init(&cfg, &env).unwrap();
    assert!(!credit.core.hvac.dynamic_ducts_active());
    let credit_dse = credit.core.hvac.effective_duct_dse();
    assert!(credit_dse > 0.0 && credit_dse < 1.0);

    // Tier 4: conditioned-space or absent ducts are unity.
    let cfg = tier_ac_config(static_ashrae_duct_config(Some(1)));
    let mut conditioned = AirConditioner::new(cfg.clone());
    conditioned.init(&cfg, &env).unwrap();
    assert_eq!(conditioned.core.hvac.effective_duct_dse(), 1.0);
    let cfg = tier_ac_config(DuctConfig::default());
    let mut absent = AirConditioner::new(cfg.clone());
    absent.init(&cfg, &env).unwrap();
    assert_eq!(absent.core.hvac.effective_duct_dse(), 1.0);
}

#[test]
fn dynamic_geometry_defers_static_fallback_failure_until_the_fallback_is_used() {
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &[1_000.0, 8_000.0],
        &[0.75; 2],
        2_250.0,
    );
    let mut typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
    typed.duct.duct_supply_leakage_frac = Some(0.60);
    typed.duct.duct_return_leakage_frac = Some(0.02);
    typed.duct.duct_supply_ua_w_k = Some(0.0);
    typed.duct.duct_return_ua_w_k = Some(0.0);
    let cfg = EquipmentConfig::from_typed(
        "dynamic extreme stage ladder AC".to_string(),
        "Air Conditioner".to_string(),
        typed,
    )
    .unwrap();
    let env = dynamic_env();

    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    assert!(eq.core.hvac.dynamic_ducts_active());
    eq.set_duct_step_context(DuctStepContext {
        raw_infiltration_m3_s: 0.2,
        ..balanced_context()
    });
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -2_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert!(
        matches!(
            eq.core.hvac.resolve_dynamic_duct_base(&env).unwrap(),
            crate::hvac::duct_distribution::DynamicDuctBase::Dynamic(_)
        ),
        "the coupled model must run even though the unused static fallback is invalid"
    );
    assert!(eq.telemetry().get(tk::DUCT_INFILTRATION_W).is_some());

    let mut fallback = AirConditioner::new(cfg.clone());
    fallback.init(&cfg, &env).unwrap();
    fallback.set_duct_step_context(DuctStepContext::default());
    let err = fallback
        .core
        .hvac
        .resolve_dynamic_duct_base(&env)
        .expect_err("an invalid static fallback must still fail when Unknown direction selects it");
    assert!(err.to_string().contains("DSE_no_regain"), "{err}");
}

#[test]
fn dynamic_duct_live_update_succeeds_with_unrepresentable_static_fallback() {
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &[1_000.0, 8_000.0],
        &[0.75; 2],
        2_250.0,
    );
    let mut typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
    typed.duct.duct_supply_leakage_frac = Some(0.60);
    typed.duct.duct_return_leakage_frac = Some(0.03);
    typed.duct.duct_supply_ua_w_k = Some(0.0);
    typed.duct.duct_return_ua_w_k = Some(0.0);
    let cfg = EquipmentConfig::from_typed(
        "dynamic extreme stage ladder AC".to_string(),
        "Air Conditioner".to_string(),
        typed,
    )
    .unwrap();
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    assert!(eq.core.hvac.dynamic_ducts_active());
    let before = eq
        .duct_distribution()
        .expect("the air conditioner exposes its duct distribution");
    assert_eq!(before.mode, hares_types::DuctDistributionMode::Dynamic);
    assert_eq!(before.effective_duct_dse, 1.0);
    assert_eq!(
        before.fallback_served_fraction, None,
        "the unrepresentable static fallback must never be masked to 1.0"
    );

    let update = hares_types::DuctSealingUpdate {
        return_leakage_frac: Some(0.02),
        ..hares_types::DuctSealingUpdate::default()
    };
    let candidate = eq
        .prepare_duct_sealing_update(update)
        .expect("the dynamic update prepares cleanly despite the fallback error");
    assert_eq!(candidate.effective_duct_dse, 1.0);
    assert_eq!(candidate.fallback_served_fraction, None);
    assert!(
        eq.apply_duct_sealing(update)
            .expect("the dynamic update applies cleanly"),
        "the leakage update changes the dynamic geometry"
    );
    let after = eq.duct_distribution().unwrap();
    assert_eq!(after.mode, hares_types::DuctDistributionMode::Dynamic);
    assert_eq!(after.effective_duct_dse, 1.0);
    assert_eq!(after.fallback_served_fraction, None);
    assert_eq!(after.return_leakage_frac, 0.02);

    eq.set_duct_step_context(DuctStepContext::default());
    let before_restore_err = eq
        .core
        .hvac
        .resolve_dynamic_duct_base(&env)
        .expect_err("the source fallback must fail when selected");
    let blob = eq.save_state().unwrap();
    let mut restored = AirConditioner::new(cfg.clone());
    restored.init(&cfg, &env).unwrap();
    restored.load_state(&blob).unwrap();
    let restored_readback = restored.duct_distribution().unwrap();
    assert_eq!(
        restored_readback.mode,
        hares_types::DuctDistributionMode::Dynamic
    );
    assert_eq!(restored_readback.effective_duct_dse, 1.0);
    assert_eq!(restored_readback.fallback_served_fraction, None);
    restored.set_duct_step_context(DuctStepContext::default());
    let err = restored
        .core
        .hvac
        .resolve_dynamic_duct_base(&env)
        .expect_err("the restored unrepresentable fallback must still fail when selected");
    assert!(err.to_string().contains("DSE_no_regain"), "{err}");
    assert_eq!(
        err.to_string(),
        before_restore_err.to_string(),
        "checkpoint restore must preserve the fallback error without adding another display prefix"
    );
}

#[test]
fn static_unity_room_ac_and_ductless_ideal_cooling_keep_bracket_arithmetic() {
    let env = dynamic_env();
    let run = |cfg: &EquipmentConfig, time_res_s: i64| {
        let mut environment = env.clone();
        environment.time_res = ChronoDuration::seconds(time_res_s);
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(cfg, &environment).unwrap();
        assert!(!eq.core.hvac.dynamic_ducts_active());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -4_000.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(
            &environment,
            Duration::from_secs(time_res_s as u64),
            &mut ports,
        )
        .unwrap();
        (
            zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling),
            eq.telemetry().get(tk::COIL_SENSIBLE_COOLING_W).unwrap(),
            eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap(),
            eq.telemetry().get(tk::ELECTRIC_KW).unwrap(),
            eq.telemetry().get(tk::SHR).unwrap(),
        )
    };

    let ductless_cfg = tier_ac_config(DuctConfig::default());
    let unity_cfg = tier_ac_config(static_ashrae_duct_config(Some(1)));
    let static_cfg = tier_ac_config(DuctConfig {
        dse_cool: Some(0.8),
        ..DuctConfig::default()
    });
    let ductless = run(&ductless_cfg, 900);
    let unity = run(&unity_cfg, 900);
    for (label, lhs, rhs) in [
        ("served sensible", ductless.0, unity.0),
        ("coil sensible", ductless.1, unity.1),
        ("coil latent", ductless.2, unity.2),
        ("electric", ductless.3, unity.3),
        ("shr", ductless.4, unity.4),
    ] {
        assert_eq!(
            lhs.to_bits(),
            rhs.to_bits(),
            "unity and ductless ideal cooling must stay bitwise identical on {label}"
        );
    }
    let static_result = run(&static_cfg, 900);
    assert!(
        (static_result.0 + 4_000.0).abs() < 1e-3,
        "explicit static DSE must close the served request, got {}",
        static_result.0
    );
    assert!(
        ductless.0 + 4_000.0 < 1e-3 && static_result.1 > ductless.1,
        "sub-unity static DSE must run the same BracketBlend inversion at a larger pre-DSE coil capacity"
    );

    // Room AC keeps unity ducts and the static BracketBlend path.
    let room_typed = crate::RoomAcConfig {
        design_airflow_m3_s: None,
        plf_cd: None,
        zone_id: Some(1),
        capacity_w: 8_000.0,
        eir: 0.33,
        shr: Some(0.75),
        fan_power_w_per_m3_s: None,
        airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W),
        setpoint: HvacSetpointConfig {
            cooling_setpoint_c: Some(24.0),
            heating_setpoint_c: Some(18.0),
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            ..HvacSetpointConfig::default()
        },
        hysteresis_c: Some(1.0),
        startup_cd: None,
        crankcase_heater_w: None,
        crankcase_heater_threshold_c: None,
        crankcase_capacity_curve_coeffs: None,
        fraction_load_served: None,
        biquadratic_x1_min: None,
        biquadratic_x1_max: None,
        biquadratic_x2_min: None,
        biquadratic_x2_max: None,
        ff_min: None,
        ff_max: None,
        plf_min: None,
        plf_max: None,
        curves: None,
        secondary_pf: None,
        min_oat_compressor_cooling_c: None,
        equipment_id: None,
    };
    let room_cfg = EquipmentConfig::from_typed(
        "dynamic test".to_string(),
        "Room AC".to_string(),
        room_typed,
    )
    .unwrap();
    let mut room_env = env.clone();
    room_env.time_res = ChronoDuration::seconds(900);
    let mut room = RoomAC::new(room_cfg.clone());
    room.init(&room_cfg, &room_env).unwrap();
    assert_eq!(room.core.hvac.effective_duct_dse(), 1.0);
    assert!(!room.core.hvac.dynamic_ducts_active());
    room.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -4_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(room.update_control(&room_env), OperatingMode::Cooling);
    let mut room_ports = PortSlots::from_declarations(room.ports());
    room.step(&room_env, Duration::from_secs(900), &mut room_ports)
        .unwrap();
    let room_served = zone_sensible(&room_ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (room_served + 4_000.0).abs() < 1e-3,
        "Room AC must keep the unchanged net-sensible inversion, got {room_served}"
    );
}

#[test]
fn cold_duct_zone_cooling_reports_zero_loss_telemetry_without_losing_physical_deposit() {
    let cfg = dynamic_ac_config_with(|_| {});
    let mut env = dynamic_env();
    env.zones
        .iter_mut()
        .find(|zone| zone.id == ZoneId(2))
        .expect("the duct zone exists")
        .temperature_c = 5.0;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let duct_deposit = zone_sensible(&ports, ZoneId(2), ThermalCategory::DuctLoss);
    assert!(
        duct_deposit > 0.0,
        "the cold duct zone must physically gain heat from the cooling airstream, got {duct_deposit} W"
    );
    let telemetry = eq.telemetry().get(tk::DUCT_LOSS_W).unwrap();
    assert_eq!(
        telemetry, 0.0,
        "HVAC Duct Losses is a nonnegative loss magnitude: a duct zone that removes heat from the airstream in cooling assists the active delivery direction and reports zero, got {telemetry} W"
    );
}

#[test]
fn dynamic_startup_preview_advances_the_runtime_timer_once() {
    const REQUEST_W: f64 = -3_000.0;
    let cfg = dynamic_ac_config_with(|typed| {
        typed.startup_cd = Some(0.25);
        typed.capacity_w = 8_000.0;
    });
    let mut env = dynamic_env();
    env.time_res = ChronoDuration::seconds(300);
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.core.hvac.config.equipment_type = super::super::HvacEquipmentType::MiniSplitCool;
    eq.core.hvac.runtime.startup.c_d = 0.25;
    eq.core.hvac.runtime.startup.time_since_start_min = 0.0;
    eq.core.hvac.runtime.startup.was_on = false;
    eq.core.hvac.runtime.startup.reset_count = 0;
    let _ = super::super::take_ideal_stage_evaluations();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(eq.ideal_capacity_has_delivery(&env, 24.0, REQUEST_W));
    assert_eq!(eq.core.hvac.runtime.startup.time_since_start_min, 0.0);
    assert_eq!(eq.core.hvac.runtime.startup.reset_count, 0);
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert_eq!(eq.core.hvac.runtime.startup.reset_count, 1);
    assert!(eq.core.hvac.runtime.startup.time_since_start_min > 0.0);
    assert_eq!(
        super::super::take_ideal_stage_evaluations(),
        1,
        "previews and commit must not re-solve the stage coil ladder"
    );
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "startup-degraded dynamic cooling must still close the request, got {served}"
    );
}

#[test]
fn dynamic_delivery_predicates_account_for_partial_bus_availability() {
    let cfg = dynamic_ac_config_with(|typed| {
        typed.duct.duct_supply_ua_w_k = Some(80.0);
        typed.duct.duct_return_ua_w_k = Some(40.0);
    });
    let mut env = dynamic_env();
    env.zones[1].temperature_c = 60.0;
    env.weather.outdoor_temp_c = 45.0;
    env.grid.voltage_pu = 0.0;
    env.grid.island_bus_voltage_pu = Some(1.0);
    env.grid.main_energized_fraction = 0.1;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -500.0,
        degraded: false,
    })
    .unwrap();

    let previewed = eq.preview_hvac_call(&env);
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let predicted = eq.ideal_capacity_has_delivery(&env, 24.0, -500.0);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert_eq!(
        predicted,
        served < 0.0,
        "ideal delivery predicate must match the availability-scaled commit: predicted={predicted}, served={served}"
    );
    assert_eq!(
        previewed,
        served < 0.0,
        "reachability preview must match the availability-scaled commit: previewed={previewed}, served={served}"
    );
}

#[test]
fn dynamic_delivery_predicates_match_commit_under_voltage_and_power_limit() {
    for (label, voltage_pu, power_limit_w) in [
        ("off-nominal voltage", 0.3, f64::INFINITY),
        ("small positive power limit", 1.0, 1.0),
    ] {
        let cfg = dynamic_ac_config_with(|typed| {
            typed.duct.duct_supply_ua_w_k = Some(80.0);
            typed.duct.duct_return_ua_w_k = Some(40.0);
        });
        let mut env = dynamic_env();
        env.zones[1].temperature_c = 60.0;
        env.weather.outdoor_temp_c = 45.0;
        env.grid.voltage_pu = voltage_pu;
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context());
        if power_limit_w.is_finite() {
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w: power_limit_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        }
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -500.0,
            degraded: false,
        })
        .unwrap();

        let previewed = eq.preview_hvac_call(&env);
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling, "{label}");
        let predicted = eq.ideal_capacity_has_delivery(&env, 24.0, -500.0);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
        if power_limit_w.is_finite() {
            assert!(
                ports.electrical.net_active_w() <= power_limit_w + 1e-6,
                "{label}: committed draw {} W must respect the {power_limit_w} W limit",
                ports.electrical.net_active_w()
            );
        }
        assert_eq!(
            predicted,
            served < 0.0,
            "{label}: ideal predicate={predicted}, served={served}"
        );
        assert_eq!(
            previewed,
            served < 0.0,
            "{label}: reachability preview={previewed}, served={served}"
        );
    }
}

#[test]
fn dynamic_reachability_admits_net_cooling_below_a_latent_dominated_full_load() {
    // Supply-dominant leakage in a humid attic makes full load latent-dominated,
    // while a low part-load request still removes net enthalpy.
    const REQUEST_W: f64 = -100.0;
    let cfg = dynamic_ac_config_with(|typed| {
        typed.capacity_w = 18_000.0;
        typed.shr = Some(0.98);
        typed.duct.duct_supply_leakage_frac = Some(0.30);
        typed.duct.duct_return_leakage_frac = Some(0.0);
    });
    let mut env = dynamic_env();
    env.zones[0].temperature_c = 29.5;
    env.zones[0].humidity_ratio = 0.009;
    env.zones[1].temperature_c = 38.0;
    env.zones[1].humidity_ratio = 0.030;
    env.weather.outdoor_temp_c = 35.0;
    env.weather.outdoor_humidity_ratio = 0.030;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.prepare_control(&env);
    let previewed = eq.preview_hvac_call(&env);
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 24.0, -1.0e15),
        "the fixture's saturated full-load point must be latent-dominated"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 24.0, REQUEST_W),
        "the low part-load request must remain attainable and net-cooling"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served_sensible = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    let served_latent = zone_latent(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served_sensible - REQUEST_W).abs() < 1.0 && served_sensible + served_latent < 0.0,
        "the {REQUEST_W} W request must commit net cooling, got sensible={served_sensible} W latent={served_latent} W"
    );
    assert!(
        previewed,
        "reachability rejected the unit at its latent-dominated saturated point even though {REQUEST_W} W commits net cooling"
    );
}

#[test]
fn dynamic_multi_stage_reachability_finds_net_cooling_below_latent_dominated_saturation() {
    const REQUEST_W: f64 = -100.0;
    for mode in [
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        crate::hvac::speed_control::SpeedControlMode::MultiSpeedInterpolated,
    ] {
        let cfg = stage_ladder_config(mode, &[9_000.0, 18_000.0], &[0.98, 0.98], 300.0);
        let mut typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
        typed.duct.duct_supply_leakage_frac = Some(0.30);
        typed.duct.duct_return_leakage_frac = Some(0.0);
        let cfg = EquipmentConfig::from_typed(
            "dynamic multi-stage AC".to_string(),
            "Air Conditioner".to_string(),
            typed,
        )
        .unwrap();
        let mut env = dynamic_env();
        env.zones[0].temperature_c = 29.5;
        env.zones[0].humidity_ratio = 0.009;
        env.zones[1].temperature_c = 38.0;
        env.zones[1].humidity_ratio = 0.030;
        env.weather.outdoor_temp_c = 35.0;
        env.weather.outdoor_humidity_ratio = 0.030;
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context());
        eq.prepare_control(&env);
        let previewed = eq.preview_hvac_call(&env);
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        assert!(
            !eq.ideal_capacity_has_delivery(&env, 24.0, -1.0e15),
            "{mode:?}: saturation must be latent-dominated"
        );
        assert!(
            eq.ideal_capacity_has_delivery(&env, 24.0, REQUEST_W),
            "{mode:?}: the low-stage request must remain attainable"
        );
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let sensible = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
        let latent = zone_latent(&ports, ZoneId(1), ThermalCategory::HvacCooling);
        assert!(
            (sensible - REQUEST_W).abs() < 1.0 && sensible + latent < 0.0,
            "{mode:?}: request must commit net cooling, got sensible={sensible} W latent={latent} W"
        );
        assert!(
            previewed,
            "{mode:?}: reachability must find the delivering lower operating point"
        );
    }
}

#[test]
fn dynamic_reachability_admits_committable_net_cooling_under_power_limits() {
    let cfg = dynamic_ac_config_with(|typed| {
        typed.capacity_w = 18_000.0;
        typed.shr = Some(0.98);
        typed.duct.duct_supply_leakage_frac = Some(0.30);
        typed.duct.duct_return_leakage_frac = Some(0.0);
    });
    let mut env = dynamic_env();
    env.zones[0].temperature_c = 29.5;
    env.zones[0].humidity_ratio = 0.009;
    env.zones[1].temperature_c = 38.0;
    env.zones[1].humidity_ratio = 0.030;
    env.weather.outdoor_temp_c = 35.0;
    env.weather.outdoor_humidity_ratio = 0.030;
    let mut confirmed_limits = 0;
    for power_limit_w in [1_600.0, 3_200.0, 6_400.0] {
        let mut preview_eq = AirConditioner::new(cfg.clone());
        preview_eq.init(&cfg, &env).unwrap();
        preview_eq.set_duct_step_context(balanced_context());
        preview_eq
            .apply_control(&ControlSignal::PowerLimit {
                max_power_w: power_limit_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        preview_eq.prepare_control(&env);
        let previewed = preview_eq.preview_hvac_call(&env);
        assert_eq!(preview_eq.update_control(&env), OperatingMode::Cooling);
        let saturated_delivers = preview_eq.ideal_capacity_has_delivery(&env, 24.0, -1.0e15);
        let mut any_committed = false;
        for request_w in [-100.0, -400.0, -1_600.0, -3_200.0, -6_400.0] {
            let mut eq = AirConditioner::new(cfg.clone());
            eq.init(&cfg, &env).unwrap();
            eq.set_duct_step_context(balanced_context());
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w: power_limit_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
            eq.prepare_control(&env);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            let sensible = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
            let latent = zone_latent(&ports, ZoneId(1), ThermalCategory::HvacCooling);
            any_committed |= sensible + latent < 0.0;
        }
        let needs_fallback = any_committed && !saturated_delivers;
        confirmed_limits += usize::from(needs_fallback);
        assert!(
            previewed || !needs_fallback,
            "{power_limit_w} W limit: saturation held off, a lower request committed net cooling, but reachability rejected the unit"
        );
    }
    assert!(
        confirmed_limits > 0,
        "fixture must prove at least one power-limited request commits net cooling"
    );
}

#[test]
fn dynamic_humid_duct_latent_gain_holds_off_when_net_total_not_cooling() {
    // High supply leakage in a very humid unconditioned duct zone makes the
    // latent gain match or exceed the sensible cooling removed.
    const REQUEST_W: f64 = -15_000.0;
    let cfg = dynamic_ac_config_with(|typed| {
        typed.capacity_w = 18_000.0;
        typed.shr = Some(0.98);
        typed.duct.duct_supply_leakage_frac = Some(0.4);
        typed.duct.duct_return_leakage_frac = Some(0.0);
    });
    let mut env = dynamic_env();
    env.zones[0].temperature_c = 29.5;
    env.zones[0].humidity_ratio = 0.009;
    env.zones[1].temperature_c = 38.0;
    env.zones[1].humidity_ratio = 0.030;
    env.weather.outdoor_temp_c = 35.0;
    env.weather.outdoor_humidity_ratio = 0.030;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(!eq.ideal_capacity_has_delivery(&env, 24.0, REQUEST_W));
    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::Off)
    );
    assert_eq!(
        zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling),
        0.0
    );
    assert_eq!(
        zone_latent(&ports, ZoneId(1), ThermalCategory::HvacCooling),
        0.0
    );
    assert_eq!(eq.core_output().flows.thermal_output_w, Some(0.0));
    assert_eq!(eq.core_output().flows.sensible_cooling_w, Some(0.0));
    assert_eq!(eq.core_output().flows.latent_cooling_w, Some(0.0));
    hares_types::validate_port_core_thermal_consistency(
        eq.descriptor(),
        eq.core_output(),
        &empty,
        &ports,
        None,
    )
    .unwrap();
    hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
        .unwrap();
}

#[test]
fn dynamic_single_speed_inverse_covers_clamped_plf_response() {
    for (label, cd, plf_min, plf_max, plr_curve) in [
        ("default clamps", 0.25, 0.7, 1.0, None),
        ("binding lower and upper clamps", 0.8, 0.6, 0.95, None),
        (
            "quadratic PLF with clamps",
            0.0,
            0.55,
            1.1,
            Some("[[0.7,0.6,-0.2]]"),
        ),
    ] {
        let cfg = dynamic_ac_config_with(|typed| {
            typed.plf_cd = Some(cd);
            typed.plf_min = Some(plf_min);
            typed.plf_max = Some(plf_max);
            typed.eir_plr_coefficients = plr_curve.map(str::to_string);
        });
        let env = dynamic_env();
        // A direct duty sweep samples attainable points on the exact forward
        // response; the ideal path must invert each sampled net request.
        for index in 1..=20 {
            let plr = index as f64 / 20.0;
            let mut sampled = AirConditioner::new(cfg.clone());
            sampled.init(&cfg, &env).unwrap();
            sampled.set_duct_step_context(balanced_context());
            assert_eq!(sampled.update_control(&env), OperatingMode::Cooling);
            sampled.core.hvac.runtime.duty_cycle = plr;
            let mut sampled_ports = PortSlots::from_declarations(sampled.ports());
            sampled
                .step(&env, Duration::from_secs(900), &mut sampled_ports)
                .unwrap();
            let request = zone_sensible(&sampled_ports, ZoneId(1), ThermalCategory::HvacCooling);
            if request >= -1.0 {
                continue;
            }
            let (_, _, ports) = run_dynamic_request(&cfg, &env, request);
            let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
            assert!(
                (served - request).abs() < 1e-3,
                "{label}: PLR {plr} produced attainable request {request}, but ideal inversion served {served}"
            );
        }
    }
}

#[test]
fn dynamic_single_speed_inverse_property_closes_attainable_requests() {
    use proptest::prelude::*;

    proptest!(ProptestConfig::with_cases(48), |(v in prop::collection::vec(0.0..1.0_f64, 18))| {
        let cfg = dynamic_ac_config_with(|typed| {
            typed.capacity_w = 1_000.0 + v[0] * 9_000.0;
            typed.fan_power_w = Some(v[1] * 800.0);
            typed.shr = Some(0.55 + v[2] * 0.45);
            typed.plf_cd = Some(v[3] * 0.8);
            typed.plf_min = Some(0.5 + v[4] * 0.3);
            typed.plf_max = Some(1.0 + v[5] * 0.1);
            typed.duct.duct_supply_ua_w_k = Some(v[6] * 80.0);
            typed.duct.duct_return_ua_w_k = Some(v[7] * 80.0);
            typed.duct.duct_supply_leakage_frac = Some(v[16] * 0.15);
            typed.duct.duct_return_leakage_frac = Some(v[17] * 0.15);
        });
        let mut env = dynamic_env();
        env.zones[0].temperature_c = 20.0 + v[8] * 10.0;
        env.zones[0].humidity_ratio = 0.004 + v[11] * 0.012;
        env.zones[1].temperature_c = -5.0 + v[9] * 65.0;
        env.weather.outdoor_temp_c = 5.0 + v[10] * 40.0;
        env.weather.outdoor_humidity_ratio = 0.004 + v[12] * 0.016;
        let context = DuctStepContext {
            raw_infiltration_m3_s: v[13] * 0.2,
            mechanical_supply_m3_s: v[14] * 0.05,
            mechanical_exhaust_m3_s: v[14] * 0.05,
            mechanical_direction: MechanicalVentilationDirection::Balanced,
        };
        let plr = 0.02 + v[15] * 0.98;

        let mut sampled = AirConditioner::new(cfg.clone());
        // Extreme SHR/humidity combinations can have no certified coil ADP;
        // those fixtures do not reach the inverse under test.
        prop_assume!(sampled.init(&cfg, &env).is_ok());
        sampled.set_duct_step_context(context);
        prop_assume!(sampled.update_control(&env) == OperatingMode::Cooling);
        sampled.core.hvac.runtime.duty_cycle = plr;
        let mut sampled_ports = PortSlots::from_declarations(sampled.ports());
        sampled
            .step(&env, Duration::from_secs(900), &mut sampled_ports)
            .unwrap();
        let request = zone_sensible(&sampled_ports, ZoneId(1), ThermalCategory::HvacCooling);
        let latent = zone_latent(&sampled_ports, ZoneId(1), ThermalCategory::HvacCooling);
        prop_assume!(request < -1.0 && request + latent < 0.0);

        let mut solved = AirConditioner::new(cfg.clone());
        solved.init(&cfg, &env).unwrap();
        solved.set_duct_step_context(context);
        solved
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request,
                degraded: false,
            })
            .unwrap();
        prop_assume!(solved.update_control(&env) == OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(solved.ports());
        solved
            .step(&env, Duration::from_secs(900), &mut ports)
            .unwrap();
        let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
        prop_assert!((served - request).abs() < 1e-3,
            "PLR {plr} produced attainable request {request}, but ideal inversion served {served}; inputs {v:?}");
    });
}

#[test]
fn dynamic_partial_bus_scales_duct_runtime_with_coil_and_fan() {
    const REQUEST_W: f64 = -4_500.0;
    const AVAILABILITY: f64 = 0.25;
    // Equal supply and return leakage removes the nonlinear infiltration
    // term, so availability must scale every remaining dynamic term once.
    let cfg = dynamic_ac_config_with(|typed| {
        typed.duct.duct_supply_leakage_frac = Some(0.05);
        typed.duct.duct_return_leakage_frac = Some(0.05);
    });
    let run = |availability: f64| {
        let mut env = dynamic_env();
        if availability < 1.0 {
            env.grid.voltage_pu = 0.0;
            env.grid.island_bus_voltage_pu = Some(1.0);
            env.grid.main_energized_fraction = availability;
        }
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context());
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: REQUEST_W,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        (
            zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling),
            zone_sensible(&ports, ZoneId(2), ThermalCategory::DuctLoss),
        )
    };
    let full = run(1.0);
    let partial = run(AVAILABILITY);
    assert!(
        (partial.0 - AVAILABILITY * full.0).abs() < 1e-6,
        "partial served {} must equal availability times full {}",
        partial.0,
        AVAILABILITY * full.0
    );
    assert!(
        (partial.1 - AVAILABILITY * full.1).abs() < 1e-6,
        "partial duct-zone gain {} must equal availability times full {}",
        partial.1,
        AVAILABILITY * full.1
    );
}

#[test]
fn dynamic_hold_off_restores_off_step_crankcase_and_oa_flow() {
    let cfg = dynamic_ac_config_with(|typed| {
        typed.capacity_w = 3_000.0;
        typed.fan_power_w = Some(300.0);
        typed.shr = Some(0.75);
        typed.duct.duct_supply_ua_w_k = Some(80.0);
        typed.duct.duct_return_ua_w_k = Some(40.0);
        typed.crankcase_heater_threshold_c = Some(50.0);
        typed.economizer = Some(crate::hvac::oa_damper::EconomizerConfig {
            changeover_setpoint_c: 0.0,
            damper: crate::hvac::oa_damper::OaDamperConfig {
                minimum_oa_flow_m3_s: 1.0e-6,
                design_oa_flow_m3_s: 1.0e-6,
                max_oa_dew_point_c: None,
                min_oa_temp_c: None,
            },
        });
    });
    let mut env = dynamic_env();
    env.zones[1].temperature_c = 60.0;
    env.weather.outdoor_temp_c = 45.0;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    env.time_res = ChronoDuration::seconds(60);
    eq.set_duct_step_context(DuctStepContext {
        raw_infiltration_m3_s: 0.5,
        mechanical_supply_m3_s: 0.02,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: MechanicalVentilationDirection::Balanced,
    });
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -500.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(
        zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling),
        0.0
    );
    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::On)
    );
    assert_eq!(eq.telemetry().get(tk::CRANKCASE_KW), Some(50.0));
    assert_eq!(eq.telemetry().get(tk::ECONOMIZER_OA_FLOW_M3_S), Some(0.0));
    hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
        .unwrap();
}

#[test]
fn dynamic_multi_stage_bracket_inverse_property_closes_attainable_requests() {
    use proptest::prelude::*;

    proptest!(ProptestConfig::with_cases(256), |(v in prop::collection::vec(0.0..1.0_f64, 18))| {
        let mode = if v[0] < 0.5 {
            crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal
        } else {
            crate::hvac::speed_control::SpeedControlMode::MultiSpeedInterpolated
        };
        let first = 1_500.0 + v[1] * 2_000.0;
        let second = first + 500.0 + v[2] * 2_000.0;
        let third = second + 500.0 + v[3] * 2_000.0;
        let fourth = third + 500.0 + v[4] * 2_000.0;
        let capacities = [first, second, third, fourth];
        let shrs = [
            0.60 + v[5] * 0.35,
            0.60 + v[6] * 0.35,
            0.60 + v[7] * 0.35,
            0.60 + v[8] * 0.35,
        ];
        let cfg = stage_ladder_config(mode, &capacities, &shrs, 50.0 + v[9] * 750.0);
        let mut typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
        typed.plf_cd = Some(v[10] * 0.8);
        typed.plf_min = Some(0.6 + v[11] * 0.3);
        typed.plf_max = Some(1.0 + v[12] * 0.1);
        typed.duct.duct_supply_ua_w_k = Some(v[13] * 60.0);
        typed.duct.duct_return_ua_w_k = Some(v[14] * 60.0);
        typed.duct.duct_supply_leakage_frac = Some(v[15] * 0.10);
        typed.duct.duct_return_leakage_frac = Some(v[16] * 0.10);
        let cfg = EquipmentConfig::from_typed(
            "dynamic multi-stage property AC".to_string(),
            "Air Conditioner".to_string(),
            typed,
        )
        .unwrap();
        let mut env = dynamic_env();
        env.zones[1].temperature_c = 10.0 + v[17] * 40.0;
        let speed_index = (v[0] * 100.0) as usize % 3;
        let speed_frac = 0.01 + v[1] * 0.98;

        let mut sampled = AirConditioner::new(cfg.clone());
        prop_assume!(sampled.init(&cfg, &env).is_ok());
        sampled.set_duct_step_context(balanced_context());
        let zone = &env.zones[0];
        let zone_wb_c =
            hares_physics::psychrometrics::zone_wet_bulb_c(zone, env.weather.pressure_pa());
        let source_temp_c = sampled.core.source_temp.compute(&env);
        let eval = sampled
            .core
            .evaluate_ideal_cooling_stages(&env, zone, zone_wb_c, 4, source_temp_c);
        prop_assume!(eval.is_ok());
        let eval = eval.unwrap();
        let low = eval.stages[speed_index];
        let high = eval.stages[speed_index + 1];
        let capacity = (1.0 - speed_frac) * low.capacity_w + speed_frac * high.capacity_w;
        let shr = if mode == crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal {
            (1.0 - speed_frac) * low.shr + speed_frac * high.shr
        } else {
            (1.0 - speed_frac) * low.shr * low.capacity_w + speed_frac * high.shr * high.capacity_w
        } / capacity;
        let fan = (1.0 - speed_frac) * low.blower_fan_w + speed_frac * high.blower_fan_w;
        let flow = (1.0 - speed_frac) * eval.flow_m3_s[speed_index]
            + speed_frac * eval.flow_m3_s[speed_index + 1];
        let resolution = sampled.core.hvac.resolve_dynamic_duct_at_flow(&env, flow);
        prop_assume!(resolution.is_ok());
        let DynamicDuctResolution::Dynamic {
            stage,
            conditions,
            context,
        } = resolution.unwrap()
        else {
            panic!("the property fixture must resolve dynamic ducts");
        };
        let operation = DuctOperation {
            part_load_ratio: 1.0,
            runtime_fraction: 1.0,
            airstream_sensible_w: -shr * capacity + fan,
            airstream_latent_w: -(1.0 - shr) * capacity,
            on_cycle_sensible_w: -shr * capacity + fan,
        };
        let forward = stage.forward(&conditions, Some(&context), &operation);
        prop_assume!(forward.is_ok());
        let forward = forward.unwrap();
        let request = forward.served_sensible_w;
        prop_assume!(request < -1.0 && request + forward.served_latent_w < 0.0);

        let (solved, _, ports) = run_dynamic_request(&cfg, &env, request);
        let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
        let solved_index = solved.telemetry().get(tk::SPEED_INDEX).unwrap();
        let solved_frac = solved.telemetry().get(tk::SPEED_FRAC).unwrap();
        prop_assert!((served - request).abs() < 1e-3,
            "{mode:?} bracket {speed_index} + {speed_frac} produced attainable request {request}, but ideal inversion served {served} at bracket {solved_index} + {solved_frac}; inputs {v:?}");
    });
}

#[test]
fn dynamic_multi_stage_cooling_saturates_at_the_reachable_maximum() {
    for mode in [
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        crate::hvac::speed_control::SpeedControlMode::MultiSpeedInterpolated,
    ] {
        let cfg = stage_ladder_config(
            mode,
            &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
            &[0.75; 4],
            300.0,
        );
        let mut typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
        typed.plf_cd = Some(0.05);
        typed.duct.duct_supply_leakage_frac = Some(0.50);
        typed.duct.duct_return_leakage_frac = Some(0.02);
        typed.duct.duct_supply_ua_w_k = Some(0.0);
        typed.duct.duct_return_ua_w_k = Some(0.0);
        let cfg = EquipmentConfig::from_typed(
            "dynamic saturation AC".to_string(),
            "Air Conditioner".to_string(),
            typed,
        )
        .unwrap();
        let mut env = dynamic_env();
        env.weather.outdoor_humidity_ratio = env.zones[0].humidity_ratio;
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context());
        let zone_wb_c = hares_physics::psychrometrics::zone_wet_bulb_c(
            &env.zones[0],
            env.weather.pressure_pa(),
        );
        let source_temp_c = eq.core.source_temp.compute(&env);
        let eval = eq
            .core
            .evaluate_ideal_cooling_stages(&env, &env.zones[0], zone_wb_c, 4, source_temp_c)
            .unwrap();
        let cooling_mode =
            if mode == crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal {
                crate::hvac::ideal_cooling::IdealCoolingMode::VariableSpeed
            } else {
                crate::hvac::ideal_cooling::IdealCoolingMode::Discrete
            };
        let outcome = super::super::dynamic_cooling::evaluate_dynamic_ideal_cooling(
            &eq.core,
            &env,
            super::super::dynamic_cooling::DynamicCoolingInputs {
                eval: &eval,
                mode: cooling_mode,
                request_w: 1.0e15,
                startup_multiplier: 1.0,
                economizer_credit_w: 0.0,
                oa_fan_power_w: 0.0,
                max_capacity_fraction: 1.0,
            },
        )
        .unwrap()
        .unwrap();
        let solution = outcome
            .outcome
            .solution
            .expect("an above-capacity request must saturate at a reachable solution");

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -1.0e15,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
        assert!(
            (served + solution.net_sensible_w).abs() < 1e-3,
            "{mode:?}: served {served} W must match the saturated inverse {solution:?}"
        );
    }
}

#[test]
fn dynamic_single_speed_cooling_saturates_at_the_reachable_delivery_trough() {
    let cfg = dynamic_ac_config_with(|typed| {
        typed.capacity_w = 1_000.0;
        typed.fan_power_w = Some(300.0);
        typed.shr = Some(0.75);
        typed.plf_cd = Some(0.05);
        typed.duct.duct_supply_leakage_frac = Some(0.50);
        typed.duct.duct_return_leakage_frac = Some(0.02);
        typed.duct.duct_supply_ua_w_k = Some(0.0);
        typed.duct.duct_return_ua_w_k = Some(0.0);
    });
    let mut env = dynamic_env();
    env.weather.outdoor_temp_c = 45.0;
    env.weather.outdoor_humidity_ratio = env.zones[0].humidity_ratio;
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    let DynamicDuctResolution::Dynamic {
        stage,
        conditions,
        context,
    } = eq.core.hvac.resolve_dynamic_duct(&env).unwrap()
    else {
        panic!("the fixture must resolve dynamic ducts");
    };
    let typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
    let zone_wb_c =
        hares_physics::psychrometrics::zone_wet_bulb_c(&env.zones[0], env.weather.pressure_pa());
    let source_temp_c = eq.core.source_temp.compute(&env);
    let eval = eq
        .core
        .evaluate_ideal_cooling_stages(&env, &env.zones[0], zone_wb_c, 1, source_temp_c)
        .unwrap();
    let stage_eval = eval.stages[0];
    let full_on_sensible_w = -stage_eval.shr * stage_eval.capacity_w + typed.fan_power_w.unwrap();
    let full_on_latent_w = -(1.0 - stage_eval.shr) * stage_eval.capacity_w;
    let forward_at = |plr: f64| {
        let plf = eq.core.hvac.part_load_factor_at(plr, 0);
        let runtime_fraction = if plf > 0.0 {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        stage
            .forward(
                &conditions,
                Some(&context),
                &DuctOperation {
                    part_load_ratio: plr,
                    runtime_fraction,
                    airstream_sensible_w: plr * full_on_sensible_w,
                    airstream_latent_w: plr * full_on_latent_w,
                    on_cycle_sensible_w: full_on_sensible_w,
                },
            )
            .unwrap()
    };
    let full = forward_at(1.0);
    let mut best_delivery_w = full.served_sensible_w;
    for index in 0..=4_096 {
        let served = forward_at(index as f64 / 4_096.0).served_sensible_w;
        best_delivery_w = best_delivery_w.min(served);
    }
    assert!(
        best_delivery_w < full.served_sensible_w - 1.0,
        "the fixture must have an interior cooling trough: best {best_delivery_w} W, full-runtime {} W",
        full.served_sensible_w
    );

    let outcome = super::super::dynamic_cooling::evaluate_dynamic_ideal_cooling(
        &eq.core,
        &env,
        super::super::dynamic_cooling::DynamicCoolingInputs {
            eval: &eval,
            mode: crate::hvac::ideal_cooling::IdealCoolingMode::SingleSpeed,
            request_w: -best_delivery_w + 1.0,
            startup_multiplier: 1.0,
            economizer_credit_w: 0.0,
            oa_fan_power_w: 0.0,
            max_capacity_fraction: 1.0,
        },
    )
    .unwrap()
    .unwrap();
    let solution = outcome.outcome.solution.unwrap_or_else(|| {
        panic!(
            "the dynamic inverse must saturate at {best_delivery_w} W, got {:?}",
            outcome.outcome
        )
    });
    assert!(
        (solution.net_sensible_w + best_delivery_w).abs() < 1e-3,
        "the inverse selected {solution:?}"
    );

    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: best_delivery_w - 1.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - best_delivery_w).abs() < 1e-3,
        "served {served} W must saturate at the reachable trough {best_delivery_w} W, not full-runtime {} W",
        full.served_sensible_w
    );
}

#[test]
fn dynamic_multi_stage_inverse_selects_the_lowest_root_across_an_interior_extremum() {
    let cfg = stage_ladder_config(
        crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
        &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
        &[0.75; 4],
        2_250.0,
    );
    let mut typed = cfg.typed::<CentralAirConditionerConfig>().unwrap();
    typed.plf_cd = Some(0.05);
    typed.duct.duct_supply_leakage_frac = Some(0.50);
    typed.duct.duct_return_leakage_frac = Some(0.02);
    typed.duct.duct_supply_ua_w_k = Some(0.0);
    typed.duct.duct_return_ua_w_k = Some(0.0);
    let cfg = EquipmentConfig::from_typed(
        "dynamic root ordering AC".to_string(),
        "Air Conditioner".to_string(),
        typed,
    )
    .unwrap();
    let mut env = dynamic_env();
    env.weather.outdoor_humidity_ratio = env.zones[0].humidity_ratio;
    let served_at = |bracket: usize, speed_frac: f64| {
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(DuctStepContext {
            raw_infiltration_m3_s: 0.2,
            ..balanced_context()
        });
        let zone_wb_c = hares_physics::psychrometrics::zone_wet_bulb_c(
            &env.zones[0],
            env.weather.pressure_pa(),
        );
        let source_temp_c = eq.core.source_temp.compute(&env);
        let eval = eq
            .core
            .evaluate_ideal_cooling_stages(&env, &env.zones[0], zone_wb_c, 4, source_temp_c)
            .unwrap();
        let blended = crate::hvac::ideal_cooling::bracket_stage_at(
            crate::hvac::ideal_cooling::BracketBlend::IntensiveShr,
            (eval.stages[bracket], eval.stages[bracket + 1]),
            speed_frac,
        );
        let flow =
            (1.0 - speed_frac) * eval.flow_m3_s[bracket] + speed_frac * eval.flow_m3_s[bracket + 1];
        let DynamicDuctResolution::Dynamic {
            stage,
            conditions,
            context,
        } = eq
            .core
            .hvac
            .resolve_dynamic_duct_at_flow(&env, flow)
            .unwrap()
        else {
            panic!("the fixture must resolve dynamic ducts");
        };
        let plf = eq.core.hvac.part_load_factor_at(1.0, bracket);
        let runtime_fraction = if plf > 0.0 {
            (1.0 / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let airstream_sensible_w = -blended.shr * blended.capacity_w + blended.blower_fan_w;
        stage
            .forward(
                &conditions,
                Some(&context),
                &DuctOperation {
                    part_load_ratio: 1.0,
                    runtime_fraction,
                    airstream_sensible_w,
                    airstream_latent_w: -(1.0 - blended.shr) * blended.capacity_w,
                    on_cycle_sensible_w: airstream_sensible_w,
                },
            )
            .unwrap()
            .served_sensible_w
    };

    let low = served_at(2, 0.0);
    let mid = served_at(2, 0.5);
    let high = served_at(2, 1.0);
    assert!(
        (mid - low).signum() != (high - mid).signum(),
        "the fixture must put an extremum inside the first bracket: low={low}, mid={mid}, high={high}"
    );
    let request = 0.5 * (mid + high);
    let mut solved = AirConditioner::new(cfg.clone());
    solved.init(&cfg, &env).unwrap();
    solved.set_duct_step_context(DuctStepContext {
        raw_infiltration_m3_s: 0.2,
        ..balanced_context()
    });
    solved
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request,
            degraded: false,
        })
        .unwrap();
    assert_eq!(solved.update_control(&env), OperatingMode::Cooling);
    let mut solved_ports = PortSlots::from_declarations(solved.ports());
    solved
        .step(&env, Duration::from_secs(900), &mut solved_ports)
        .unwrap();
    let selected = solved.telemetry().get(tk::SPEED_FRAC).unwrap();
    let mut first_root = None;
    'brackets: for bracket in 0..3 {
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
    let selected_bracket = solved.telemetry().get(tk::SPEED_INDEX).unwrap() as usize;
    assert!(
        selected_bracket == expected_bracket && (selected - expected_frac).abs() < 0.01,
        "the inverse must select the lowest root bracket {expected_bracket} frac {expected_frac}, not bracket {selected_bracket} frac {selected}; low={low}, mid={mid}, high={high}, request={request}"
    );
}

#[test]
fn dynamic_cooling_steady_steps_allocate_nothing() {
    for cfg in [
        dynamic_ac_config_with(|_| {}),
        stage_ladder_config(
            crate::hvac::speed_control::SpeedControlMode::VariableSpeedIdeal,
            &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
            &[0.75; 4],
            300.0,
        ),
    ] {
        let env = dynamic_env();
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(balanced_context());
        let mut ports = PortSlots::from_declarations(eq.ports());
        for _ in 0..2 {
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -4_200.0,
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
            capacity_w: -4_200.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let after = hares_types::alloc_count::thread_allocations()
            .expect("this crate's test build installs the counting allocator");
        assert_eq!(after - before, 0, "steady dynamic cooling step");
    }
}

#[test]
fn dynamic_cooling_respects_per_stage_plf_bounds() {
    const REQUEST_W: f64 = -4_500.0;
    let cfg = dynamic_ac_config_with(|typed| {
        typed.plf_cd = Some(0.0);
        typed.plf_min = Some(0.70);
        typed.plf_max = Some(1.0);
    });
    let env = dynamic_env();
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.core.hvac.config.stage_plf_bounds = Some(vec![(0.70, 0.85)]);
    eq.set_duct_step_context(balanced_context());
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
    let served = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    assert!(
        (served - REQUEST_W).abs() < 1e-3,
        "per-stage PLF bounds excluding unity must still close the {REQUEST_W} W request, got {served} W"
    );
}

#[test]
fn dynamic_cooling_delivers_net_sensible_cooling_despite_humid_duct_moisture_gain() {
    // High-SHR coil with leaky ducts in a humid unconditioned attic: return
    // leakage and unbalanced supply-leakage infiltration add a small latent
    // moisture gain (forward.served_latent_w > 0) while net sensible and total
    // enthalpy delivery remain strongly cooling (< 0). The unit must still
    // cool the zone rather than holding off and letting indoor temperature
    // run away.
    const REQUEST_W: f64 = -4_500.0;
    let mut cfg = dynamic_ac_config_with(|typed| {
        typed.capacity_w = 18_000.0;
        typed.shr = Some(0.98);
        typed.duct.duct_supply_leakage_frac = Some(0.133);
        typed.duct.duct_return_leakage_frac = Some(0.067);
    });
    cfg.zone_capacitance_j_per_k = 7_200_000.0;
    let mut env = dynamic_env();
    env.zones[0].temperature_c = 29.5;
    env.zones[0].humidity_ratio = 0.009;
    env.zones[1].temperature_c = 38.0;
    env.zones[1].humidity_ratio = 0.016;
    env.weather.outdoor_temp_c = 35.0;
    env.weather.outdoor_humidity_ratio = 0.016;

    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.set_duct_step_context(balanced_context());
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    assert!(
        eq.core.coil_delivers_cooling(&env),
        "coil with strong net sensible and total cooling must report deliverable even when duct moisture gain exceeds coil dehumidification"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 28.0, REQUEST_W),
        "ideal delivery predicate must accept a net-cooling dynamic step with positive duct moisture gain"
    );

    let empty = PortSlots::from_declarations(eq.ports());
    let mut ports = empty.clone();
    eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

    let served_sensible = zone_sensible(&ports, ZoneId(1), ThermalCategory::HvacCooling);
    let zone1_thermal = ports
        .thermal
        .iter()
        .find(|item| item.zone == ZoneId(1))
        .expect("served zone thermal port must exist");
    let zone1_moisture_kg_s = ports
        .humidity
        .iter()
        .find(|item| item.zone == ZoneId(1))
        .map(|item| item.moisture_mass_flow_kg_s)
        .unwrap_or(0.0);

    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::Cooling),
        "unit must stay in Cooling mode when delivering net sensible and total cooling"
    );
    assert!(
        (served_sensible - REQUEST_W).abs() < 1.0,
        "unit must close the {REQUEST_W} W sensible cooling request, got {served_sensible} W"
    );
    assert!(
        zone1_thermal.latent_gain_w > 0.0 && zone1_moisture_kg_s > 0.0,
        "fixture precondition: humid duct leakage must produce net positive latent/moisture gain into zone 1, got latent={} W, moisture={} kg/s",
        zone1_thermal.latent_gain_w,
        zone1_moisture_kg_s
    );
    assert!(
        zone1_thermal.sensible_gain_w + zone1_thermal.latent_gain_w < 0.0,
        "net total enthalpy transfer into zone 1 must remain cooling"
    );
    hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new()).expect(
        "cooling step with net positive duct moisture gain must satisfy CoreOutput contract",
    );
    hares_types::validate_port_core_thermal_consistency(
        eq.descriptor(),
        eq.core_output(),
        &empty,
        &ports,
        None,
    )
    .expect("port and core thermal flows must stay consistent");
    assert_eq!(eq.core_output().flows.latent_cooling_w, Some(0.0));
    assert_eq!(eq.telemetry().get(tk::LATENT_COOLING_W), Some(0.0));
    let net_cooling_w = -(zone1_thermal.sensible_gain_w + zone1_thermal.latent_gain_w);
    let ebm_baseline_w = eq.telemetry().get(tk::EBM_BASELINE_POWER_KW).unwrap();
    assert!(
        (ebm_baseline_w - net_cooling_w * 0.33).abs() < 1e-6,
        "EBM baseline must use net sensible-plus-latent cooling {net_cooling_w} W, not the clamped latent-cooling channel; got {ebm_baseline_w} W"
    );

    let checkpoint = eq.save_state().unwrap();
    let mut restored = AirConditioner::new(cfg.clone());
    restored.init(&cfg, &env).unwrap();
    restored.load_state(&checkpoint).unwrap();
    assert_eq!(restored.core_output().flows.latent_cooling_w, Some(0.0));
    hares_types::validate_core_contract(
        restored.descriptor(),
        restored.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "restored output from a positive-latent net-cooling step must satisfy CoreOutput contract",
    );
}
