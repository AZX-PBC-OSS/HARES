//! Behavioral coverage of discrete multi-stage DX heating on the ideal-mode
//! path: explicit speed-mode overrides, post-defrost ladder bracketing,
//! extensive stage blending, the top-stage ER threshold, preview/staging and
//! commit agreement, defrost interaction, and off-path speed-fraction cleanup.

use std::time::Duration;

use hares_types::{ControlSignal, OperatingMode, telemetry_keys as tk};

use super::*;
use crate::hvac::SpeedControlMode;
use crate::hvac::heat_pump::constants::DEFROST_POWER_MULTIPLIER_NUMERATOR;
use crate::hvac::heat_pump::defrost::{DefrostControl, DefrostCycleState, DefrostStrategy};
use crate::hvac::heat_pump::heater::defrost_availability::HpCurveSelection;

const TOP_FAN_POWER_W: f64 = 200.0;
const AIRFLOW_M3_S_PER_W: f64 = 4.0e-5;
/// Custom PLF curve: 0.9 at PLR 1.0 and 0.75 at PLR 0.5, so a full-on
/// discrete bracket that wrongly evaluated the curve would show a non-unity
/// PLF and a skewed compressor draw.
const CUSTOM_PLF_CURVE: [f64; 3] = [0.6, 0.3, 0.0];

/// Standard normalized PLF curve (`PLF(1.0) = 1.0`, `PLF(0.5) = 0.875`)
/// representing `1 - 0.25 * (1 - PLR)`.
const NORMALIZED_PLF_CURVE: [f64; 3] = [0.75, 0.25, 0.0];

const DISCRETE_MODES: [SpeedControlMode; 4] = [
    SpeedControlMode::TwoSpeedSetpoint,
    SpeedControlMode::TwoSpeedTime,
    SpeedControlMode::TwoSpeedAlternating,
    SpeedControlMode::MultiSpeedInterpolated,
];

const STEP_SECONDS: [i64; 3] = [300, 900, 3600];

fn custom_plf_at(plr: f64) -> f64 {
    CUSTOM_PLF_CURVE[0] + CUSTOM_PLF_CURVE[1] * plr + CUSTOM_PLF_CURVE[2] * plr * plr
}

fn discrete_heating_config_with(
    mode: SpeedControlMode,
    capacities_w: &[f64],
    eirs: &[f64],
    curve_ratios: &[(f64, f64)],
    force_ideal: bool,
    mutate: impl FnOnce(&mut crate::HeatPumpHeaterConfig),
) -> EquipmentConfig {
    assert_eq!(capacities_w.len(), eirs.len());
    assert_eq!(capacities_w.len(), curve_ratios.len());
    let mut typed = crate::HeatPumpHeaterConfig {
        reject_unknown_keys: crate::RejectUnknownKeys,
        common: crate::HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            zone_id: Some(1),
            heating_eir: Some(*eirs.last().unwrap_or(&0.33)),
            stage_heating_capacities_w: Some(capacities_w.to_vec()),
            stage_heating_eirs: Some(eirs.to_vec()),
            backup_capacity_w: Some(5_000.0),
            backup_eir: Some(1.0),
            number_of_speeds: capacities_w.len() as u8,
            is_mini_split: false,
            speed_control_mode: Some(mode),
            fan_power_w: Some(TOP_FAN_POWER_W),
            airflow_m3_s_per_w: Some(AIRFLOW_M3_S_PER_W),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            hysteresis_c: Some(1.0),
            duct: crate::DuctConfig {
                dse_heat: Some(1.0),
                ..Default::default()
            },
            eir_plr_coefficients: Some(
                serde_json::to_string(&vec![CUSTOM_PLF_CURVE; capacities_w.len()])
                    .expect("PLF curves serialize"),
            ),
            ..Default::default()
        },
        er_lockout_temp_c: Some(100.0),
        max_oat_supplemental_c: Some(21.0),
        ..Default::default()
    };
    mutate(&mut typed);
    let mut cfg =
        EquipmentConfig::from_typed("Discrete HP".to_string(), "ASHP Heater".to_string(), typed)
            .expect("discrete heater config builds");
    let mut curves = Vec::with_capacity(capacities_w.len() * 2);
    for &(capacity_ratio, eir_ratio) in curve_ratios {
        curves.push([capacity_ratio, 0.0, 0.0, 0.0, 0.0, 0.0]);
        curves.push([eir_ratio, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        serde_json::to_string(&curves)
            .expect("biquadratic curves serialize")
            .into(),
    );
    if force_ideal {
        cfg.test_extras_mut()
            .insert("use_ideal_capacity".to_string(), true.into());
    }
    cfg
}

fn identity_ratios(count: usize) -> Vec<(f64, f64)> {
    vec![(1.0, 1.0); count]
}

fn discrete_heating_config(
    mode: SpeedControlMode,
    capacities_w: &[f64],
    eirs: &[f64],
) -> EquipmentConfig {
    discrete_heating_config_with(
        mode,
        capacities_w,
        eirs,
        &identity_ratios(capacities_w.len()),
        true,
        |_| {},
    )
}

fn warm_env(zone_temp_c: f64, dt_s: i64) -> EnvironmentState {
    let mut env = make_env(zone_temp_c, dt_s);
    env.weather.outdoor_temp_c = 8.0;
    env
}

fn cold_defrost_env(zone_temp_c: f64, dt_s: i64) -> EnvironmentState {
    let mut env = make_env(zone_temp_c, dt_s);
    env.weather.outdoor_temp_c = 0.0;
    env.weather.outdoor_humidity_ratio = 0.004;
    env
}

fn run_ideal_heating(
    cfg: &EquipmentConfig,
    env: &EnvironmentState,
    request_w: f64,
    dt_s: i64,
) -> (ASHPHeater, OperatingMode) {
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(cfg, env).expect("heater init");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: request_w,
        degraded: false,
    })
    .expect("ideal capacity signal");
    let mode = eq.update_control(env);
    eq.step(env, Duration::from_secs(dt_s as u64), &mut make_ports())
        .expect("heater step");
    (eq, mode)
}

fn fan_power_for_nominal(capacity_w: f64, top_capacity_w: f64) -> f64 {
    let ratio = capacity_w / top_capacity_w;
    TOP_FAN_POWER_W * ratio * ratio * ratio
}

#[test]
fn non_mini_split_init_preserves_explicit_speed_control_modes() {
    for mode in [
        SpeedControlMode::TwoSpeedSetpoint,
        SpeedControlMode::TwoSpeedTime,
        SpeedControlMode::TwoSpeedAlternating,
        SpeedControlMode::MultiSpeedInterpolated,
        SpeedControlMode::VariableSpeedIdeal,
    ] {
        let capacities = [4_000.0, 8_000.0];
        let eirs = [0.33, 0.30];
        let cfg = discrete_heating_config(mode, &capacities, &eirs);
        let env = warm_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).expect("heater init");
        assert_eq!(
            eq.core.hvac.config.speed_control_mode, mode,
            "explicit {mode:?} override must survive non-mini-split init"
        );
    }

    for (number_of_speeds, expected) in [
        (1u8, SpeedControlMode::SingleSpeed),
        (2u8, SpeedControlMode::TwoSpeedTime),
        (3u8, SpeedControlMode::MultiSpeedInterpolated),
    ] {
        let capacities: Vec<f64> = (1..=number_of_speeds)
            .map(|stage| 4_000.0 * f64::from(stage))
            .collect();
        let eirs = vec![0.33; capacities.len()];
        let cfg = discrete_heating_config_with(
            SpeedControlMode::SingleSpeed,
            &capacities,
            &eirs,
            &identity_ratios(capacities.len()),
            true,
            |typed| {
                typed.common.speed_control_mode = None;
                typed.common.number_of_speeds = number_of_speeds;
            },
        );
        let env = warm_env(18.0, 900);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).expect("heater init");
        assert_eq!(
            eq.core.hvac.config.speed_control_mode, expected,
            "with no explicit mode, number_of_speeds={number_of_speeds} keeps the default mapping"
        );
    }
}

#[test]
fn non_mini_split_explicit_modes_select_matching_no_curve_plf_cd_and_respect_override() {
    let env = warm_env(18.0, 900);

    let variable_cfg = discrete_heating_config_with(
        SpeedControlMode::VariableSpeedIdeal,
        &[2_500.0, 5_000.0, 7_500.0, 10_000.0],
        &[0.35; 4],
        &identity_ratios(4),
        false,
        |typed| {
            typed.common.eir_plr_coefficients = None;
            typed.common.backup_capacity_w = Some(0.0);
        },
    );
    let (var_eq, _) = run_ideal_heating(&variable_cfg, &env, 1_250.0, 900);
    let var_tel = var_eq.telemetry();
    let var_plr = var_tel.get(tk::PART_LOAD_RATIO).unwrap();
    let var_plf = var_tel.get(tk::PART_LOAD_FACTOR).unwrap();
    assert!(
        var_plr < 1.0,
        "request must land below Stage 0 to exercise cycling; plr={var_plr}"
    );
    assert_eq!(
        var_plf, 1.0,
        "VariableSpeedIdeal without a PLF curve must cycle with Cd = 0.0; got {var_plf} at PLR {var_plr}"
    );

    for mode in [
        SpeedControlMode::TwoSpeedSetpoint,
        SpeedControlMode::TwoSpeedTime,
        SpeedControlMode::TwoSpeedAlternating,
    ] {
        let two_cfg = discrete_heating_config_with(
            mode,
            &[5_000.0, 10_000.0],
            &[0.35, 0.35],
            &identity_ratios(2),
            false,
            |typed| {
                typed.common.eir_plr_coefficients = None;
                typed.common.backup_capacity_w = Some(0.0);
            },
        );
        let (two_eq, _) = run_ideal_heating(&two_cfg, &env, 1_500.0, 900);
        let two_tel = two_eq.telemetry();
        let two_plr = two_tel.get(tk::PART_LOAD_RATIO).unwrap();
        let two_plf = two_tel.get(tk::PART_LOAD_FACTOR).unwrap();
        let expected = 1.0 - 0.11 * (1.0 - two_plr);
        assert!(
            two_plr < 1.0,
            "{mode:?}: request must land below Stage 0; plr={two_plr}"
        );
        assert!(
            (two_plf - expected).abs() < 1e-9,
            "{mode:?} without a PLF curve must cycle with Cd = 0.11 (expected {expected} at PLR {two_plr}); got {two_plf}"
        );
    }

    let override_cfg = discrete_heating_config_with(
        SpeedControlMode::VariableSpeedIdeal,
        &[2_500.0, 5_000.0, 7_500.0, 10_000.0],
        &[0.35; 4],
        &identity_ratios(4),
        false,
        |typed| {
            typed.common.eir_plr_coefficients = None;
            typed.common.plf_cd = Some(0.18);
            typed.common.backup_capacity_w = Some(0.0);
        },
    );
    let (override_eq, _) = run_ideal_heating(&override_cfg, &env, 1_250.0, 900);
    let override_tel = override_eq.telemetry();
    let override_plr = override_tel.get(tk::PART_LOAD_RATIO).unwrap();
    let override_plf = override_tel.get(tk::PART_LOAD_FACTOR).unwrap();
    let expected_override = 1.0 - 0.18 * (1.0 - override_plr);
    assert!(
        (override_plf - expected_override).abs() < 1e-9,
        "explicit plf_cd override must win over VariableSpeedIdeal default (expected {expected_override} at PLR {override_plr}); got {override_plf}"
    );
}

#[test]
fn discrete_ideal_exact_stage_zero_boundary_runs_full_on_without_power_step() {
    let env = warm_env(18.0, 900);
    let cfg = discrete_heating_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.25],
    );

    let (at_eq, at_mode) = run_ideal_heating(&cfg, &env, 4_000.0, 900);
    assert_eq!(at_mode, OperatingMode::HeatingHP);
    let tel_at = at_eq.telemetry();
    assert_eq!(tel_at.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(tel_at.get(tk::SPEED_FRAC), Some(0.0));
    assert_eq!(tel_at.get(tk::PART_LOAD_RATIO), Some(1.0));
    assert_eq!(
        tel_at.get(tk::PART_LOAD_FACTOR),
        Some(1.0),
        "exact Stage-0 ceiling is full-on and must not apply the cycling PLF curve"
    );
    assert_eq!(tel_at.get(tk::RUNTIME_FRACTION), Some(1.0));
    let at_comp_w = tel_at.get(tk::COMPRESSOR_KW).unwrap();
    assert!(
        (at_comp_w - 4_000.0 * 0.33).abs() < 1e-6,
        "exact Stage-0 compressor draw must equal C_0 * E_0, got {at_comp_w}"
    );

    let (above_eq, _) = run_ideal_heating(&cfg, &env, 4_000.001, 900);
    let tel_above = above_eq.telemetry();
    assert_eq!(tel_above.get(tk::PART_LOAD_FACTOR), Some(1.0));
    let above_comp_w = tel_above.get(tk::COMPRESSOR_KW).unwrap();
    assert!(
        above_comp_w >= at_comp_w && (above_comp_w - at_comp_w).abs() < 1e-2,
        "full-on operation across [C_0, C_max] must have no downward power step: \
         at={at_comp_w} W, above={above_comp_w} W"
    );

    // For a standard normalized PLF curve (PLF(1.0) = 1.0), compressor power is
    // two-sided continuous across C_0 - eps, C_0, and C_0 + eps.
    let norm_cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.25],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.eir_plr_coefficients = Some(
                serde_json::to_string(&vec![NORMALIZED_PLF_CURVE; 2])
                    .expect("normalized PLF curves serialize"),
            );
        },
    );
    let (norm_below, _) = run_ideal_heating(&norm_cfg, &env, 4_000.0 - 0.001, 900);
    let (norm_at, _) = run_ideal_heating(&norm_cfg, &env, 4_000.0, 900);
    let (norm_above, _) = run_ideal_heating(&norm_cfg, &env, 4_000.0 + 0.001, 900);
    let p_below = norm_below.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    let p_at = norm_at.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    let p_above = norm_above.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    assert!(
        p_below <= p_at
            && p_at <= p_above
            && (p_at - p_below).abs() < 1e-2
            && (p_above - p_at).abs() < 1e-2,
        "normalized PLF curve must be continuous across C_0 - eps, C_0, C_0 + eps: \
         below={p_below} W, at={p_at} W, above={p_above} W"
    );
}

#[test]
fn discrete_ideal_below_stage_zero_cycles_on_stage_zero_across_modes_and_steps() {
    let capacities = [4_000.0, 8_000.0];
    let eirs = [0.33, 0.28];
    for mode in DISCRETE_MODES {
        let cfg = discrete_heating_config(mode, &capacities, &eirs);
        for dt_s in STEP_SECONDS {
            let env = warm_env(18.0, dt_s);
            let request_w = 2_000.0;
            let (eq, mode_committed) = run_ideal_heating(&cfg, &env, request_w, dt_s);
            assert_eq!(
                mode_committed,
                OperatingMode::HeatingHP,
                "{mode:?} dt={dt_s}: below Stage 0 is compressor-only"
            );
            let tel = eq.telemetry();
            assert_eq!(tel.get(tk::SPEED_INDEX), Some(0.0));
            assert_eq!(tel.get(tk::SPEED_FRAC), Some(0.0));
            let plr = tel.get(tk::PART_LOAD_RATIO).unwrap();
            assert!((plr - 0.5).abs() < 1e-12, "{mode:?} dt={dt_s}: PLR={plr}");
            let plf = tel.get(tk::PART_LOAD_FACTOR).unwrap();
            assert!(
                (plf - custom_plf_at(0.5)).abs() < 1e-12,
                "{mode:?} dt={dt_s}: Stage-0 PLF must use the cycling curve, got {plf}"
            );
            let rtf = tel.get(tk::RUNTIME_FRACTION).unwrap();
            assert!(
                (rtf - 0.5 / plf).abs() < 1e-12,
                "{mode:?} dt={dt_s}: RTF must be PLR/PLF, got {rtf}"
            );
            let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
            assert!(
                (hp_w - request_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: below Stage 0 delivers the request, got {hp_w}"
            );
            let expected_fan_w = fan_power_for_nominal(4_000.0, 8_000.0) * 0.5;
            let fan_w = tel.get(tk::FAN_KW).unwrap();
            assert!(
                (fan_w - expected_fan_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: Stage-0 fan draw must be F_0 * PLR, got {fan_w}"
            );
            assert_eq!(tel.get(tk::ER_CAPACITY_W), Some(0.0));
        }
    }
}

#[test]
fn discrete_ideal_mid_bracket_blends_stages_extensively_across_modes_and_steps() {
    let capacities = [4_000.0, 8_000.0];
    let eirs = [0.33, 0.25];
    let curve_ratios = [(1.2, 1.0), (0.8, 1.5)];
    let corrected_low_w = 4_000.0 * 1.2;
    let corrected_high_w = 8_000.0 * 0.8;
    let request_w = 5_600.0;
    let fraction = (request_w - corrected_low_w) / (corrected_high_w - corrected_low_w);
    let expected_compressor_w =
        (1.0 - fraction) * corrected_low_w * 0.33 * 1.0 + fraction * corrected_high_w * 0.25 * 1.5;
    let expected_fan_w = (1.0 - fraction) * fan_power_for_nominal(4_000.0, 8_000.0)
        + fraction * fan_power_for_nominal(8_000.0, 8_000.0);

    for mode in DISCRETE_MODES {
        let cfg =
            discrete_heating_config_with(mode, &capacities, &eirs, &curve_ratios, true, |_| {});
        for dt_s in STEP_SECONDS {
            let env = warm_env(18.0, dt_s);
            let (eq, mode_committed) = run_ideal_heating(&cfg, &env, request_w, dt_s);
            assert_eq!(
                mode_committed,
                OperatingMode::HeatingHP,
                "{mode:?} dt={dt_s}: mid-bracket must stay compressor-only"
            );
            let tel = eq.telemetry();
            assert_eq!(tel.get(tk::SPEED_INDEX), Some(0.0));
            let speed_frac = tel.get(tk::SPEED_FRAC).unwrap();
            assert!(
                (speed_frac - fraction).abs() < 1e-12,
                "{mode:?} dt={dt_s}: speed_frac={speed_frac}, expected {fraction}"
            );
            assert_eq!(tel.get(tk::PART_LOAD_RATIO), Some(1.0));
            assert_eq!(
                tel.get(tk::PART_LOAD_FACTOR),
                Some(1.0),
                "{mode:?} dt={dt_s}: full-on bracket must ignore the custom PLF curve"
            );
            assert_eq!(tel.get(tk::RUNTIME_FRACTION), Some(1.0));
            let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
            assert!(
                (hp_w - request_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: mid-bracket delivers the request, got {hp_w}"
            );
            let compressor_w = tel.get(tk::COMPRESSOR_KW).unwrap();
            assert!(
                (compressor_w - expected_compressor_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: extensive compressor power must be {expected_compressor_w}, got {compressor_w}"
            );
            let fan_w = tel.get(tk::FAN_KW).unwrap();
            assert!(
                (fan_w - expected_fan_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: blended fan power must be {expected_fan_w}, got {fan_w}"
            );
            assert_eq!(tel.get(tk::ER_CAPACITY_W), Some(0.0));
        }
    }
}

struct LadderBlendCase {
    label: &'static str,
    capacities_w: &'static [f64],
    eirs: &'static [f64],
    request_w: f64,
    expected_index: usize,
    expected_frac: f64,
    expected_compressor_w: f64,
    expected_fan_w: f64,
}

#[test]
fn multi_speed_ideal_three_and_four_stage_brackets_blend_extensively() {
    let cases = [
        LadderBlendCase {
            label: "three-stage",
            capacities_w: &[3_000.0, 6_000.0, 9_000.0],
            eirs: &[0.33, 0.30, 0.27],
            request_w: 7_500.0,
            expected_index: 1,
            expected_frac: 0.5,
            expected_compressor_w: 0.5 * 6_000.0 * 0.30 + 0.5 * 9_000.0 * 0.27,
            expected_fan_w: 0.5 * fan_power_for_nominal(6_000.0, 9_000.0)
                + 0.5 * fan_power_for_nominal(9_000.0, 9_000.0),
        },
        LadderBlendCase {
            label: "four-stage",
            capacities_w: &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
            eirs: &[0.34, 0.32, 0.30, 0.28],
            request_w: 5_000.0,
            expected_index: 1,
            expected_frac: 0.5,
            expected_compressor_w: 0.5 * 4_000.0 * 0.32 + 0.5 * 6_000.0 * 0.30,
            expected_fan_w: 0.5 * fan_power_for_nominal(4_000.0, 8_000.0)
                + 0.5 * fan_power_for_nominal(6_000.0, 8_000.0),
        },
    ];
    for case in cases {
        let LadderBlendCase {
            label,
            capacities_w,
            eirs,
            request_w,
            expected_index,
            expected_frac,
            expected_compressor_w,
            expected_fan_w,
        } = case;
        let cfg =
            discrete_heating_config(SpeedControlMode::MultiSpeedInterpolated, capacities_w, eirs);
        for dt_s in STEP_SECONDS {
            let env = warm_env(18.0, dt_s);
            let (eq, mode_committed) = run_ideal_heating(&cfg, &env, request_w, dt_s);
            assert_eq!(
                mode_committed,
                OperatingMode::HeatingHP,
                "{label} dt={dt_s}"
            );
            let tel = eq.telemetry();
            assert_eq!(
                tel.get(tk::SPEED_INDEX),
                Some(expected_index as f64),
                "{label} dt={dt_s}"
            );
            let speed_frac = tel.get(tk::SPEED_FRAC).unwrap();
            assert!(
                (speed_frac - expected_frac).abs() < 1e-12,
                "{label} dt={dt_s}: speed_frac={speed_frac}"
            );
            assert_eq!(tel.get(tk::PART_LOAD_RATIO), Some(1.0));
            assert_eq!(tel.get(tk::PART_LOAD_FACTOR), Some(1.0));
            assert_eq!(tel.get(tk::RUNTIME_FRACTION), Some(1.0));
            let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
            assert!(
                (hp_w - request_w).abs() < 1e-6,
                "{label} dt={dt_s}: hp={hp_w}"
            );
            let compressor_w = tel.get(tk::COMPRESSOR_KW).unwrap();
            assert!(
                (compressor_w - expected_compressor_w).abs() < 1e-6,
                "{label} dt={dt_s}: compressor={compressor_w}, expected {expected_compressor_w}"
            );
            let fan_w = tel.get(tk::FAN_KW).unwrap();
            assert!(
                (fan_w - expected_fan_w).abs() < 1e-6,
                "{label} dt={dt_s}: fan={fan_w}, expected {expected_fan_w}"
            );
            assert_eq!(tel.get(tk::ER_CAPACITY_W), Some(0.0));
        }
    }
}

#[test]
fn discrete_ideal_startup_ramp_scales_extensive_delivery_power_and_er_residual() {
    let startup_cd = 0.25;
    let mut cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.25],
        &identity_ratios(2),
        false,
        |_| {},
    );
    cfg.test_extras_mut()
        .insert("startup_cd".to_string(), startup_cd.into());
    let env = warm_env(18.0, 60);
    let request_w = 6_000.0;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.set_sequential_allocation_mode(true);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: request_w,
        degraded: false,
    })
    .expect("ideal capacity signal");
    let mode = eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut make_ports())
        .expect("heater step");

    let t_full_min = 20.0 * startup_cd + 0.4;
    let startup_multiplier =
        (-1.025_f64 * (-3.799_36_f64 * 0.5 / t_full_min).exp() + 1.025).clamp(0.0, 1.0);
    let expected_hp_w = request_w * startup_multiplier;
    let expected_fan_w =
        0.5 * (fan_power_for_nominal(4_000.0, 8_000.0) + fan_power_for_nominal(8_000.0, 8_000.0));
    let expected_full_on_compressor_w = 0.5 * 4_000.0 * 0.33 + 0.5 * 8_000.0 * 0.25;
    let expected_compressor_w = expected_full_on_compressor_w * startup_multiplier;
    let expected_er_w = request_w - expected_hp_w - expected_fan_w;
    assert_eq!(mode, OperatingMode::HeatingHPAndER);
    let tel = eq.telemetry();
    let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
    let compressor_w = tel.get(tk::COMPRESSOR_KW).unwrap();
    let fan_w = tel.get(tk::FAN_KW).unwrap();
    let er_w = tel.get(tk::ER_CAPACITY_W).unwrap();
    let thermal_w = tel.get(tk::THERMAL_OUTPUT_W).unwrap();
    assert_eq!(tel.get(tk::SPEED_FRAC), Some(0.5));
    assert_eq!(tel.get(tk::EIR_RATIO), Some(1.0));
    assert_eq!(tel.get(tk::DEFROST_TIME_FRACTION), Some(0.0));
    assert_eq!(tel.get(tk::STARTUP_MULTIPLIER), Some(startup_multiplier));
    assert!(
        (hp_w - expected_hp_w).abs() < 1e-6,
        "startup delivery must be {expected_hp_w} W, got {hp_w} W"
    );
    assert!(
        (compressor_w - expected_compressor_w).abs() < 1e-6,
        "extensive startup compressor power must be {expected_compressor_w} W, got {compressor_w} W"
    );
    assert!((fan_w - expected_fan_w).abs() < 1e-6);
    assert!((er_w - expected_er_w).abs() < 1e-6);
    assert!((thermal_w - request_w).abs() < 1e-6);
}

#[test]
fn discrete_ideal_exact_interior_stage_boundary_runs_full_on() {
    let cfg = discrete_heating_config(
        SpeedControlMode::MultiSpeedInterpolated,
        &[3_000.0, 6_000.0, 9_000.0],
        &[0.33, 0.30, 0.27],
    );
    let env = warm_env(18.0, 900);
    let (eq, mode) = run_ideal_heating(&cfg, &env, 6_000.0, 900);

    assert_eq!(mode, OperatingMode::HeatingHP);
    let tel = eq.telemetry();
    let speed_index = tel.get(tk::SPEED_INDEX).unwrap();
    let speed_frac = tel.get(tk::SPEED_FRAC).unwrap();
    assert!(
        (speed_index == 0.0 && speed_frac == 1.0) || (speed_index == 1.0 && speed_frac == 0.0),
        "the exact stage boundary may use either equivalent bracket representation, \
         got index={speed_index}, frac={speed_frac}"
    );
    assert_eq!(tel.get(tk::PART_LOAD_RATIO), Some(1.0));
    assert_eq!(
        tel.get(tk::PART_LOAD_FACTOR),
        Some(1.0),
        "an exact interior stage request is full-on, not Stage-0-style cycling"
    );
    assert_eq!(tel.get(tk::RUNTIME_FRACTION), Some(1.0));
    assert!(
        (tel.get(tk::COMPRESSOR_KW).unwrap() - 6_000.0 * 0.30).abs() < 1e-6,
        "the selected stage must not acquire a cycling power penalty at its exact boundary"
    );
}

#[test]
fn discrete_ideal_top_stage_equality_keeps_er_off_and_strict_excess_uses_residual() {
    let capacities = [4_000.0, 8_000.0];
    let eirs = [0.33, 0.28];
    let top_fan_w = fan_power_for_nominal(8_000.0, 8_000.0);
    let available_heat_w = 8_000.0 + top_fan_w;
    for mode in DISCRETE_MODES {
        let cfg = discrete_heating_config_with(
            mode,
            &capacities,
            &eirs,
            &identity_ratios(2),
            true,
            |typed| {
                typed.common.backup_capacity_w = Some(4_000.0);
            },
        );
        for dt_s in STEP_SECONDS {
            let env = warm_env(18.0, dt_s);
            let (eq, mode_committed) = run_ideal_heating(&cfg, &env, available_heat_w, dt_s);
            assert_eq!(
                mode_committed,
                OperatingMode::HeatingHP,
                "{mode:?} dt={dt_s}: equality boundary must not call backup"
            );
            let tel = eq.telemetry();
            assert_eq!(tel.get(tk::SPEED_INDEX), Some(1.0));
            assert_eq!(tel.get(tk::SPEED_FRAC), Some(0.0));
            assert_eq!(tel.get(tk::PART_LOAD_RATIO), Some(1.0));
            assert_eq!(tel.get(tk::PART_LOAD_FACTOR), Some(1.0));
            assert_eq!(tel.get(tk::RUNTIME_FRACTION), Some(1.0));
            let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
            let fan_w = tel.get(tk::FAN_KW).unwrap();
            let er_w = tel.get(tk::ER_CAPACITY_W).unwrap();
            assert!(
                (hp_w - 8_000.0).abs() < 1e-6,
                "{mode:?} dt={dt_s}: hp={hp_w}"
            );
            assert!(
                (fan_w - top_fan_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: fan={fan_w}"
            );
            assert_eq!(
                er_w, 0.0,
                "{mode:?} dt={dt_s}: equality boundary has zero ER"
            );
            let thermal_w = tel.get(tk::THERMAL_OUTPUT_W).unwrap();
            assert!(
                (thermal_w - available_heat_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: top stage must deliver the exact request, got {thermal_w}"
            );

            let request_w = available_heat_w + 800.0;
            let (eq, mode_committed) = run_ideal_heating(&cfg, &env, request_w, dt_s);
            assert_eq!(
                mode_committed,
                OperatingMode::HeatingHPAndER,
                "{mode:?} dt={dt_s}: strict excess must call backup"
            );
            let tel = eq.telemetry();
            let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
            let fan_w = tel.get(tk::FAN_KW).unwrap();
            let er_w = tel.get(tk::ER_CAPACITY_W).unwrap();
            assert!(
                (hp_w - 8_000.0).abs() < 1e-6,
                "{mode:?} dt={dt_s}: hp={hp_w}"
            );
            assert!(
                (fan_w - top_fan_w).abs() < 1e-6,
                "{mode:?} dt={dt_s}: fan={fan_w}"
            );
            let expected_residual = request_w - 8_000.0 - top_fan_w;
            assert!(
                (er_w - expected_residual).abs() < 1e-6,
                "{mode:?} dt={dt_s}: ER must carry exactly the residual above HP and fan, got {er_w}"
            );
            assert_eq!(tel.get(tk::SPEED_INDEX), Some(1.0));
        }
    }
}

#[test]
fn discrete_ideal_capacity_limit_applies_once_and_sets_the_er_ceiling() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.28],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
        },
    );
    let env = warm_env(18.0, 900);
    let run_with_limit = |request_w: f64| -> (ASHPHeater, OperatingMode) {
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &env).expect("heater init");
        eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.25 })
            .expect("capacity limit");
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .expect("ideal capacity signal");
        let mode = eq.update_control(&env);
        eq.step(&env, Duration::from_secs(900), &mut make_ports())
            .expect("step");
        (eq, mode)
    };

    let (limited, mode_committed) = run_with_limit(9_000.0);
    assert_eq!(mode_committed, OperatingMode::HeatingHPAndER);
    let tel = limited.telemetry();
    assert_eq!(tel.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(tel.get(tk::SPEED_FRAC), Some(0.0));
    let plr = tel.get(tk::PART_LOAD_RATIO).unwrap();
    assert!(
        (plr - 0.5).abs() < 1e-12,
        "25% of the 8000 W ladder maximum must cycle Stage 0 at PLR 0.5, got {plr}"
    );
    let plf = tel.get(tk::PART_LOAD_FACTOR).unwrap();
    assert!((plf - custom_plf_at(0.5)).abs() < 1e-12);
    let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
    let fan_w = tel.get(tk::FAN_KW).unwrap();
    assert!(
        (hp_w - 2_000.0).abs() < 1e-6,
        "the external limit must apply once to the ladder maximum, got {hp_w}"
    );
    let expected_stage_zero_fan_w = fan_power_for_nominal(4_000.0, 8_000.0) * 0.5;
    assert!(
        (fan_w - expected_stage_zero_fan_w).abs() < 1e-6,
        "the limited Stage-0 fan must be F_0 * PLR, got {fan_w}"
    );
    let er_w = tel.get(tk::ER_CAPACITY_W).unwrap();
    let expected_er_w: f64 = (9_000.0_f64 - 2_000.0 - expected_stage_zero_fan_w).min(4_000.0);
    assert!(
        (er_w - expected_er_w).abs() < 1e-6,
        "the backup must cover the residual above the limited coil and fan, got {er_w}"
    );

    let boundary_request_w = 2_000.0 + expected_stage_zero_fan_w;
    let (at_ceiling, mode_committed) = run_with_limit(boundary_request_w);
    assert_eq!(
        mode_committed,
        OperatingMode::HeatingHP,
        "the equality boundary of the limited available heat must keep ER off"
    );
    let tel = at_ceiling.telemetry();
    assert_eq!(tel.get(tk::ER_CAPACITY_W), Some(0.0));
    let thermal_w = tel.get(tk::THERMAL_OUTPUT_W).unwrap();
    assert!(
        (thermal_w - boundary_request_w).abs() < 1e-6,
        "limited Stage 0 coil plus fan must deliver the exact request, got {thermal_w}"
    );

    let above_request_w = boundary_request_w + 50.0;
    let (above_delivering_bracket, mode_committed) = run_with_limit(above_request_w);
    assert_eq!(
        mode_committed,
        OperatingMode::HeatingHPAndER,
        "the ER decision must use the capped request's delivering Stage-0 fan, not full top-stage fan heat"
    );
    let tel = above_delivering_bracket.telemetry();
    assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(2_000.0));
    assert!(
        (tel.get(tk::FAN_KW).unwrap() - expected_stage_zero_fan_w).abs() < 1e-6,
        "the delivering bracket's fan must stay at the cubic Stage-0 draw"
    );
    assert!(
        (tel.get(tk::ER_CAPACITY_W).unwrap() - 50.0).abs() < 1e-6,
        "backup must close the residual above the delivering coil and fan"
    );
    assert!(
        (tel.get(tk::THERMAL_OUTPUT_W).unwrap() - above_request_w).abs() < 1e-6,
        "the delivering coil, fan, and residual backup must meet the request"
    );
}

#[test]
fn discrete_ideal_preview_staging_er_and_commit_agree() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.28],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
        },
    );
    let env = warm_env(18.0, 900);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");

    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 6_000.0,
        degraded: false,
    })
    .expect("ideal capacity signal");
    assert!(
        eq.preview_hvac_call(&env),
        "mid-bracket request preview must report delivery"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 6_000.0),
        "mid-bracket request must report deliverable capacity"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
    assert!((eq.core.hvac.runtime.last_speed_frac - 0.5).abs() < 1e-12);
    assert_eq!(eq.core.hvac.runtime.duty_cycle, 1.0);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("step");
    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap();
    assert!((hp_w - 6_000.0).abs() < 1e-6, "commit hp={hp_w}");

    // A revised request above the top-stage ceiling re-brackets to the top
    // stage and engages the exact backup residual through refresh.
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 9_000.0,
        degraded: false,
    })
    .expect("revised ideal capacity signal");
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    eq.refresh_ideal_capacity_staging(&env);
    assert_eq!(eq.core.operating_mode, OperatingMode::HeatingHPAndER);
    assert_eq!(eq.core.hvac.runtime.last_speed_index, 1);
    assert_eq!(eq.core.hvac.runtime.last_speed_frac, 0.0);

    let fresh = warm_env(18.0, 900);
    let (eq, mode_committed) = run_ideal_heating(&cfg, &fresh, 9_000.0, 900);
    assert_eq!(mode_committed, OperatingMode::HeatingHPAndER);
    let expected_residual = 9_000.0 - 8_000.0 - TOP_FAN_POWER_W;
    let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap();
    assert!(
        (er_w - expected_residual).abs() < 1e-6,
        "committed residual er={er_w}, expected {expected_residual}"
    );

    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &fresh).expect("heater init");
    eq.prepare_control(&fresh);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 9_000.0,
        degraded: false,
    })
    .expect("ideal capacity signal");
    assert!(eq.ideal_capacity_has_delivery(&fresh, 21.0, 9_000.0));
    assert_eq!(eq.update_control(&fresh), OperatingMode::HeatingHPAndER);
}

#[test]
fn discrete_ideal_preview_agrees_with_commit_when_power_limit_sheds_backup() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::MultiSpeedInterpolated,
        &[4_000.0, 8_000.0],
        &[0.33, 0.28],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
        },
    );
    let env = warm_env(18.0, 900);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 2_600.0,
        ramp_rate_w_per_s: None,
    })
    .expect("power limit");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 9_000.0,
        degraded: false,
    })
    .expect("ideal capacity signal");
    assert!(
        eq.preview_hvac_call(&env),
        "preview must still report delivery while the compressor carries the request"
    );
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 9_000.0));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("step");
    let tel = eq.telemetry();
    assert_eq!(
        tel.get(tk::ER_CAPACITY_W),
        Some(0.0),
        "power limit must shed the on/off backup element first"
    );
    let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
    assert!(
        (hp_w - 8_000.0).abs() < 1e-6,
        "compressor output survives shedding backup, got {hp_w}"
    );
}

#[test]
fn discrete_ideal_forced_heating_keeps_the_forced_top_stage() {
    let cfg = discrete_heating_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.28],
    );
    let env = warm_env(18.0, 900);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .expect("forced heating mode");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 6_000.0,
        degraded: false,
    })
    .expect("ideal capacity signal");
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("step");

    let tel = eq.telemetry();
    assert_eq!(
        tel.get(tk::SPEED_INDEX),
        Some(1.0),
        "forced heating must retain the forced top stage rather than re-bracketing the request"
    );
    assert_eq!(tel.get(tk::SPEED_FRAC), Some(0.0));
    assert_eq!(tel.get(tk::PART_LOAD_RATIO), Some(0.75));
    assert!((tel.get(tk::HP_CAPACITY_W).unwrap() - 6_000.0).abs() < 1e-6);
    let expected_compressor_w = 6_000.0 * 0.28 / custom_plf_at(0.75);
    assert!(
        (tel.get(tk::COMPRESSOR_KW).unwrap() - expected_compressor_w).abs() < 1e-6,
        "forced top-stage power must use the top stage's EIR and cycling PLF"
    );
}

#[test]
fn discrete_ideal_off_outage_and_reset_exits_clear_last_speed_frac() {
    let cfg = discrete_heating_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.28],
    );
    let env = warm_env(18.0, 900);

    let setup_mid_bracket = |cfg: &EquipmentConfig, env: &EnvironmentState| {
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(cfg, env).expect("heater init");
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 6_000.0,
            degraded: false,
        })
        .expect("ideal capacity signal");
        assert_eq!(eq.update_control(env), OperatingMode::HeatingHP);
        assert!((eq.core.hvac.runtime.last_speed_frac - 0.5).abs() < 1e-12);
        eq
    };

    let mut eq = setup_mid_bracket(&cfg, &env);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .expect("mode override");
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert_eq!(eq.core.hvac.runtime.last_speed_frac, 0.0);

    let mut eq = setup_mid_bracket(&cfg, &env);
    let mut outage_env = env.clone();
    outage_env.grid.voltage_pu = 0.0;
    assert_eq!(eq.update_control(&outage_env), OperatingMode::Off);
    assert_eq!(eq.core.hvac.runtime.last_speed_frac, 0.0);

    let mut eq = setup_mid_bracket(&cfg, &env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .expect("zero ideal capacity signal");
    eq.refresh_ideal_capacity_staging(&env);
    assert_eq!(eq.core.operating_mode, OperatingMode::Off);
    assert_eq!(eq.core.hvac.runtime.last_speed_frac, 0.0);
}

#[test]
fn heater_control_error_after_top_stage_clears_speed_index_and_duty() {
    let cfg = discrete_heating_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.28],
    );
    let env = warm_env(18.0, 900);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 8_000.0,
        degraded: false,
    })
    .expect("top-stage ideal request");
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("top-stage step");
    assert_eq!(eq.core.hvac.runtime.last_speed_index, 1);
    assert_eq!(eq.telemetry().get(tk::SPEED_INDEX), Some(1.0));

    // Install a schedule missing the next timestamp so prepare_control parks a
    // control error.
    eq.core.hvac.thermostat_fsm.cooling_setpoint_source =
        Some(hares_types::ScheduleSource::TimeWindows {
            windows: vec![hares_types::TimeWindow::new(
                hares_types::DayFilter::Any,
                0,
                1,
                25.0,
            )],
            default: None,
            rng_state: None,
        });
    let mut failing_env = env.clone();
    failing_env.current_time += chrono::Duration::minutes(15);
    eq.prepare_control(&failing_env);
    assert!(eq.core.hvac.has_control_error());

    let mode = eq.update_control(&failing_env);
    assert_eq!(mode, OperatingMode::Off);
    assert_eq!(eq.core.hvac.runtime.duty_cycle, 0.0);
    assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
    assert_eq!(eq.core.hvac.runtime.last_speed_frac, 0.0);
    assert!(
        eq.step(&failing_env, Duration::from_secs(900), &mut make_ports())
            .is_err(),
        "step must surface the parked control error"
    );

    // Clearing the schedule fault on a subsequent idle step publishes the full
    // off-state tuple without retaining the pre-error top-stage index.
    eq.core.hvac.thermostat_fsm.cooling_setpoint_source = None;
    let idle_env = warm_env(24.0, 900);
    assert_eq!(eq.update_control(&idle_env), OperatingMode::Off);
    eq.step(&idle_env, Duration::from_secs(900), &mut make_ports())
        .expect("idle step after cleared fault");
    let tel = eq.telemetry();
    assert_eq!(tel.get(tk::DUTY_CYCLE), Some(0.0));
    assert_eq!(tel.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(tel.get(tk::SPEED_FRAC), Some(0.0));
}

#[test]
fn discrete_ideal_post_defrost_ladder_brackets_the_request() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.defrost.control = DefrostControl::Timed;
            typed.defrost.strategy = DefrostStrategy::ReverseCycle;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.capacity_reduction_factor = 1.0;
        },
    );
    let env = cold_defrost_env(18.0, 900);
    // At 4000 W the pre-defrost ladder sits exactly on Stage 0, but frost
    // derating pushes Stage 0 below the request into a mid-bracket blend.
    let (eq, mode_committed) = run_ideal_heating(&cfg, &env, 4_000.0, 900);
    assert_eq!(mode_committed, OperatingMode::HeatingHP);
    let tel = eq.telemetry();
    assert!(
        tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0) > 0.0,
        "fixture precondition: defrost must be active"
    );
    assert_eq!(tel.get(tk::SPEED_INDEX), Some(0.0));
    let speed_frac = tel.get(tk::SPEED_FRAC).unwrap();
    assert!(
        speed_frac > 0.0,
        "post-defrost bracketing must move the 4000 W request off Stage 0, got speed_frac={speed_frac}"
    );
    assert_eq!(tel.get(tk::PART_LOAD_RATIO), Some(1.0));
    assert_eq!(tel.get(tk::PART_LOAD_FACTOR), Some(1.0));
    let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
    assert!(
        (hp_w - 4_000.0).abs() < 1e-6,
        "the post-defrost bracket must still deliver the request, got {hp_w}"
    );
}

#[test]
fn continuous_reverse_cycle_zero_post_defrost_capacity_keeps_power_and_backup() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(8_000.0);
            typed.defrost.control = DefrostControl::OnDemand;
            typed.defrost.strategy = DefrostStrategy::ReverseCycle;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.capacity_reduction_factor = 0.0;
        },
    );
    let env = cold_defrost_env(18.0, 900);
    let (eq, mode_committed) = run_ideal_heating(&cfg, &env, 5_000.0, 900);
    assert_eq!(mode_committed, OperatingMode::HeatingHPAndER);
    let tel = eq.telemetry();
    assert!(
        tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0) > 0.0,
        "fixture precondition: continuous defrost must be active"
    );
    assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(0.0));
    assert!(
        tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0) > 0.0,
        "the pre-defrost fallback must keep the compressor operating point alive"
    );
    assert!(
        tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0) > 0.0,
        "continuous reverse-cycle defrost power must still be metered"
    );
    let er_w = tel.get(tk::ER_CAPACITY_W).unwrap();
    let fan_w = tel.get(tk::FAN_KW).unwrap();
    assert!(
        (er_w + fan_w - 5_000.0).abs() < 1e-6,
        "backup plus fan must close the request while the post-defrost coil is zero: \
         er={er_w}, fan={fan_w}"
    );
}

#[test]
fn discrete_ideal_compressor_power_uses_the_pre_defrost_extensive_basis() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.25],
        &identity_ratios(2),
        true,
        |typed| {
            typed.defrost.control = DefrostControl::OnDemand;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.0;
            typed.common.backup_capacity_w = Some(0.0);
        },
    );
    let env = cold_defrost_env(18.0, 900);
    // 5000 W sits mid-bracket on the post-defrost ladder from the 4000/8000
    // identity ladder once frost and the resistive element are accounted for.
    let request_w = 5_000.0;
    let (eq, mode_committed) = run_ideal_heating(&cfg, &env, request_w, 900);
    assert_eq!(mode_committed, OperatingMode::HeatingHP);
    let tel = eq.telemetry();
    assert!(
        tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0) > 0.0,
        "fixture precondition: defrost must be active"
    );
    let speed_frac = tel.get(tk::SPEED_FRAC).unwrap();
    assert!(speed_frac > 0.0, "request must land mid-bracket");
    let pre_low_w = 4_000.0;
    let pre_high_w = 8_000.0;
    let pre_eir_low = 0.33;
    let pre_eir_high = 0.25;
    let pre_power_w =
        (1.0 - speed_frac) * pre_low_w * pre_eir_low + speed_frac * pre_high_w * pre_eir_high;
    let defrost_time_fraction = tel.get(tk::DEFROST_TIME_FRACTION).unwrap();
    let power_multiplier = DEFROST_POWER_MULTIPLIER_NUMERATOR * (1.0 - defrost_time_fraction);
    let expected_compressor_w = pre_power_w * power_multiplier;
    let compressor_w = tel.get(tk::COMPRESSOR_KW).unwrap();
    assert!(
        (compressor_w - expected_compressor_w).abs() < 1e-6,
        "compressor power must use the pre-defrost extensive basis: got {compressor_w}, expected {expected_compressor_w}"
    );
}

#[test]
fn discrete_ideal_preview_motor_power_matches_commit_across_defrost_weather() {
    let curve_ratios = [(1.2, 1.0), (0.8, 1.5)];
    for outdoor_c in [0.0, 8.0] {
        for request_w in [2_000.0, 5_600.0] {
            let cfg = discrete_heating_config_with(
                SpeedControlMode::TwoSpeedSetpoint,
                &[4_000.0, 8_000.0],
                &[0.33, 0.25],
                &curve_ratios,
                true,
                |typed| {
                    typed.common.fan_power_w = Some(0.0);
                    typed.common.backup_capacity_w = Some(0.0);
                    typed.defrost.control = DefrostControl::OnDemand;
                    typed.defrost.strategy = DefrostStrategy::ReverseCycle;
                    typed.defrost.defrost_discrete_cycle = false;
                },
            );
            let mut env = cold_defrost_env(18.0, 900);
            env.weather.outdoor_temp_c = outdoor_c;
            let mut eq = ASHPHeater::new(cfg.clone());
            eq.init(&cfg, &env).expect("heater init");
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .expect("ideal capacity signal");
            eq.update_control(&env);

            let point = eq.core.hp_available_operating_point(
                &env,
                HpCurveSelection {
                    curve_capacity_w: 0.0,
                    stage_capacity_w: 0.0,
                    speed_index: 0,
                    speed_frac: 0.0,
                    zone_temp_c: env.zones[0].temperature_c,
                    selected_plr: None,
                    discrete_ideal_bracket: true,
                },
                Some(request_w),
            );
            let bracket = point
                .discrete
                .expect("ideal request selects a discrete bracket");
            assert_eq!(
                bracket.full_on,
                request_w == 5_600.0,
                "the requests must exercise cycling and full-on brackets"
            );
            assert_eq!(
                point.defrost.is_some_and(|step| step.weather.active),
                outdoor_c == 0.0,
                "the weather cases must exercise active and inactive defrost"
            );
            let preview_w = eq.core.step_defrost_delivery(&point).motor_electric_w;

            eq.step(&env, Duration::from_secs(900), &mut make_ports())
                .expect("heater step");
            let committed_w = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap();
            assert!(committed_w > 0.0);
            assert_eq!(
                preview_w.to_bits(),
                committed_w.to_bits(),
                "OAT={outdoor_c}, request={request_w}: preview {preview_w} W must match \
                 committed {committed_w} W"
            );
        }
    }
}

#[test]
fn discrete_ideal_continuous_resistive_defrost_netting_and_stage_zero_continuity() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(0.0);
            typed.defrost.control = DefrostControl::Timed;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.defrost_time_fraction = 0.1;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.5;
        },
    );
    let env = cold_defrost_env(18.0, 900);
    let element_capacity_w = 1_000.0 * 0.1 * 0.5;

    // Read the defrost capacity multiplier at the same conditions to derive
    // the exact Stage-0 post-defrost ceiling.
    let (reference_step, _) = run_ideal_heating(&cfg, &env, 1_000.0, 900);
    let capacity_multiplier = reference_step
        .telemetry()
        .get(tk::DEFROST_CAPACITY_MULTIPLIER)
        .expect("the reference step publishes the defrost capacity multiplier");
    let stage0_post_w = 4_000.0 * capacity_multiplier;

    let (below, _) = run_ideal_heating(&cfg, &env, 1_000.0, 900);
    let tel = below.telemetry();
    assert_eq!(tel.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(tel.get(tk::SPEED_FRAC), Some(0.0));
    let duty = tel.get(tk::DUTY_CYCLE).unwrap();
    let plr = tel.get(tk::PART_LOAD_RATIO).unwrap();
    assert_eq!(duty, plr, "solved duty must be written back for telemetry");
    let plf = tel.get(tk::PART_LOAD_FACTOR).unwrap();
    let rtf = tel.get(tk::RUNTIME_FRACTION).unwrap();
    assert!((rtf - (plr / plf).clamp(0.0, 1.0)).abs() < 1e-12);
    let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
    let er_w = tel.get(tk::ER_CAPACITY_W).unwrap();
    assert!(
        (hp_w + er_w - 1_000.0).abs() < 1e-6,
        "coil plus element must close the below-Stage-0 request, got {:.6}",
        hp_w + er_w
    );
    assert!(
        (er_w - element_capacity_w * rtf).abs() < 1e-6,
        "element heat must scale with runtime fraction, got {er_w}"
    );

    let boundary_request_w = stage0_post_w + element_capacity_w;
    let (at_boundary, _) = run_ideal_heating(&cfg, &env, boundary_request_w, 900);
    let tel_at = at_boundary.telemetry();
    let at_hp = tel_at.get(tk::HP_CAPACITY_W).unwrap();
    let at_er = tel_at.get(tk::ER_CAPACITY_W).unwrap();
    assert!(
        (at_hp + at_er - boundary_request_w).abs() < 1e-6,
        "the exact Stage-0 boundary must deliver the request, got {:.6}",
        at_hp + at_er
    );
    assert_eq!(tel_at.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(tel_at.get(tk::SPEED_FRAC), Some(0.0));
    assert_eq!(tel_at.get(tk::PART_LOAD_RATIO), Some(1.0));
    assert_eq!(
        tel_at.get(tk::PART_LOAD_FACTOR),
        Some(1.0),
        "exact Stage-0 continuous-element ceiling must run full-on with PLF 1.0"
    );
    assert_eq!(tel_at.get(tk::RUNTIME_FRACTION), Some(1.0));
    let at_comp_w = tel_at.get(tk::COMPRESSOR_KW).unwrap();

    let (just_above, _) = run_ideal_heating(&cfg, &env, boundary_request_w + 0.001, 900);
    let just_above_comp_w = just_above.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    assert!(
        just_above_comp_w >= at_comp_w && (just_above_comp_w - at_comp_w).abs() < 1e-2,
        "crossing the continuous-element Stage-0 ceiling must not drop compressor power: \
         at={at_comp_w} W, just_above={just_above_comp_w} W"
    );

    let above_request_w = boundary_request_w + 100.0;
    let (above, mode_committed) = run_ideal_heating(&cfg, &env, above_request_w, 900);
    assert_eq!(mode_committed, OperatingMode::HeatingHP);
    let tel_above = above.telemetry();
    assert_eq!(tel_above.get(tk::PART_LOAD_RATIO), Some(1.0));
    assert_eq!(tel_above.get(tk::PART_LOAD_FACTOR), Some(1.0));
    assert_eq!(tel_above.get(tk::RUNTIME_FRACTION), Some(1.0));
    assert_eq!(tel_above.get(tk::DUTY_CYCLE), Some(1.0));
    let above_hp = tel_above.get(tk::HP_CAPACITY_W).unwrap();
    let above_er = tel_above.get(tk::ER_CAPACITY_W).unwrap();
    assert!(
        (above_er - element_capacity_w).abs() < 1e-6,
        "above Stage 0 the element delivers its full capacity, got {above_er}"
    );
    assert!(
        (above_hp + above_er - above_request_w).abs() < 1e-6,
        "above Stage 0 the coil target plus element must close the request, got {:.6}",
        above_hp + above_er
    );

    // With a normalized PLF curve (PLF(1.0) = 1.0), compressor power is
    // two-sided continuous across the continuous-element Stage-0 boundary.
    let norm_cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.eir_plr_coefficients = Some(
                serde_json::to_string(&vec![NORMALIZED_PLF_CURVE; 2])
                    .expect("normalized PLF curves serialize"),
            );
            typed.defrost.control = DefrostControl::Timed;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.defrost_time_fraction = 0.1;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.5;
        },
    );
    let (norm_below, _) = run_ideal_heating(&norm_cfg, &env, boundary_request_w - 0.001, 900);
    let (norm_at, _) = run_ideal_heating(&norm_cfg, &env, boundary_request_w, 900);
    let (norm_above, _) = run_ideal_heating(&norm_cfg, &env, boundary_request_w + 0.001, 900);
    let p_below = norm_below.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    let p_at = norm_at.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    let p_above = norm_above.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    assert!(
        p_below <= p_at
            && p_at <= p_above
            && (p_at - p_below).abs() < 1e-2
            && (p_above - p_at).abs() < 1e-2,
        "normalized PLF curve must be continuous across the continuous-element Stage-0 boundary: \
         below={p_below} W, at={p_at} W, above={p_above} W"
    );
}

#[test]
fn continuous_resistive_defrost_capacity_limit_closes_the_request_with_backup() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(4_000.0);
            typed.defrost.control = DefrostControl::Timed;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.defrost_time_fraction = 0.1;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.5;
        },
    );
    let env = cold_defrost_env(18.0, 900);
    let request_w = 1_450.0;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.25 })
        .expect("capacity limit");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: request_w,
        degraded: false,
    })
    .expect("ideal capacity signal");

    assert_eq!(
        eq.update_control(&env),
        OperatingMode::HeatingHPAndER,
        "the ER ceiling must use the cycling request's actual fan and element delivery"
    );
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("step");
    let tel = eq.telemetry();
    let hp_w = tel.get(tk::HP_CAPACITY_W).unwrap();
    let fan_w = tel.get(tk::FAN_KW).unwrap();
    let element_heat_w = -tel.get(tk::DEFROST_Q_W).unwrap();
    let backup_w = tel.get(tk::BACKUP_ER_KW).unwrap();
    let capacity_multiplier = tel.get(tk::DEFROST_CAPACITY_MULTIPLIER).unwrap();
    let expected_hp_w = 8_000.0 * capacity_multiplier * 0.25;
    assert!(
        (hp_w - expected_hp_w).abs() < 1e-6,
        "the external coil cap applies once: got {hp_w}, expected {expected_hp_w}"
    );
    assert!(
        (hp_w + fan_w + element_heat_w + backup_w - request_w).abs() < 1e-6,
        "coil, fan, defrost element, and backup must close the request: \
         hp={hp_w}, fan={fan_w}, element={element_heat_w}, backup={backup_w}"
    );
    assert!(
        backup_w > 0.0,
        "the capped cycling operating point cannot cover this request without backup"
    );
}

#[test]
fn discrete_ideal_discrete_defrosting_keeps_hp_on_and_meters_defrost_while_er_covers_load() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(8_000.0);
            typed.er_lockout_temp_c = Some(10.0);
            typed.defrost.control = DefrostControl::OnDemand;
            typed.defrost.strategy = DefrostStrategy::ReverseCycle;
            typed.defrost.defrost_discrete_cycle = true;
        },
    );
    let env = cold_defrost_env(18.0, 60);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .expect("ideal capacity signal");
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
    let plr = eq.core.hvac.runtime.duty_cycle;
    assert!(plr > 0.0, "pre-defrost fallback must keep PLR > 0");
    eq.step(&env, Duration::from_secs(60), &mut make_ports())
        .expect("step");

    let tel = eq.telemetry();
    assert_eq!(
        tel.get(tk::HP_CAPACITY_W),
        Some(0.0),
        "a discrete reverse-cycle defrost event zeroes coil heat"
    );
    let defrost_extra_w = tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0);
    assert!(
        defrost_extra_w > 0.0,
        "the defrost event must still meter its draw, got {defrost_extra_w}"
    );
    let compressor_w = tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0);
    assert!(
        compressor_w > 0.0,
        "hp_on must remain true during the discrete event"
    );
    let er_w = tel.get(tk::ER_CAPACITY_W).unwrap_or(0.0);
    let fan_w = tel.get(tk::FAN_KW).unwrap_or(0.0);
    assert!(
        er_w > 0.0,
        "backup must cover the load while the coil is zero, got {er_w}"
    );
    assert!(
        (er_w + fan_w - 5_000.0).abs() < 1e-6,
        "backup plus fan must cover the request, got {:.6}",
        er_w + fan_w
    );
}

#[test]
fn zero_capacity_ladder_releases_discrete_resistive_defrost_and_uses_backup() {
    let mut cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(8_000.0);
            typed.common.fan_power_w = Some(0.0);
            typed.hp_lockout_temp_c = Some(-50.0);
            typed.defrost.control = DefrostControl::OnDemand;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = true;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 1.0;
        },
    );
    // Both stages retain ordinary capacity at the 8 C rating point, but their
    // cold-temperature curves clamp to zero at -20 C.
    let curves = [
        [0.6, 0.0, 0.0, 0.05, 0.0, 0.0],
        [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        [0.6, 0.0, 0.0, 0.05, 0.0, 0.0],
        [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ];
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        serde_json::to_string(&curves)
            .expect("cold-condition curves serialize")
            .into(),
    );
    let mut env = cold_defrost_env(18.0, 60);
    env.weather.outdoor_temp_c = -20.0;
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 500.0,
        degraded: false,
    })
    .expect("ideal capacity signal");

    assert_eq!(
        eq.update_control(&env),
        OperatingMode::HeatingER,
        "a zero pre-defrost ladder releases the compressor, so backup must carry the request"
    );
    eq.step(&env, Duration::from_secs(60), &mut make_ports())
        .expect("step");
    let tel = eq.telemetry();
    assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(tel.get(tk::ER_CAPACITY_W), Some(500.0));
    assert_eq!(tel.get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
}

#[test]
fn zero_capacity_limit_releases_continuous_resistive_defrost_and_uses_backup() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(8_000.0);
            typed.defrost.control = DefrostControl::Timed;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.defrost_time_fraction = 0.1;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.5;
        },
    );
    let env = cold_defrost_env(18.0, 900);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .expect("capacity limit");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 500.0,
        degraded: false,
    })
    .expect("ideal capacity signal");

    assert_eq!(
        eq.update_control(&env),
        OperatingMode::HeatingER,
        "a zero external ceiling must release the compressor instead of solving a defrost-duty HP call"
    );
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("step");
    let tel = eq.telemetry();
    assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(tel.get(tk::COMPRESSOR_KW), Some(0.0));
    assert_eq!(tel.get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
    let backup_w = tel.get(tk::BACKUP_ER_KW).unwrap();
    let fan_w = tel.get(tk::FAN_KW).unwrap();
    assert!(
        (backup_w + fan_w - 500.0).abs() < 1e-6,
        "backup and its blower must close the request without the compressor: backup={backup_w}, fan={fan_w}"
    );
}

#[test]
fn zero_capacity_limit_suppresses_discrete_resistive_defrost_and_uses_backup() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(8_000.0);
            typed.common.fan_power_w = Some(0.0);
            typed.defrost.control = DefrostControl::OnDemand;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = true;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 1.0;
        },
    );
    let env = cold_defrost_env(18.0, 60);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .expect("capacity limit");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 500.0,
        degraded: false,
    })
    .expect("ideal capacity signal");

    assert_eq!(
        eq.update_control(&env),
        OperatingMode::HeatingER,
        "a zero external ceiling suppresses the defrost event, so backup must carry the request"
    );
    eq.step(&env, Duration::from_secs(60), &mut make_ports())
        .expect("step");
    let tel = eq.telemetry();
    assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(tel.get(tk::ER_CAPACITY_W), Some(500.0));
    assert_eq!(tel.get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
}

#[test]
fn forced_ideal_zero_capacity_limit_suppresses_discrete_resistive_defrost() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(8_000.0);
            typed.common.fan_power_w = Some(0.0);
            typed.defrost.control = DefrostControl::OnDemand;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = true;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 1.0;
        },
    );
    let env = cold_defrost_env(18.0, 60);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .expect("forced heating mode");
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .expect("capacity limit");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 500.0,
        degraded: false,
    })
    .expect("ideal capacity signal");

    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    eq.step(&env, Duration::from_secs(60), &mut make_ports())
        .expect("step");

    let tel = eq.telemetry();
    assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(tel.get(tk::ER_CAPACITY_W), Some(0.0));
    assert_eq!(tel.get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
}

#[test]
fn two_speed_time_fine_cycling_dwell_is_preserved_at_sixty_seconds() {
    let cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedTime,
        &[4_000.0, 8_000.0],
        &[0.33, 0.33],
        &identity_ratios(2),
        false,
        |typed| {
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
        },
    );
    let mut env = warm_env(18.0, 60);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &env).expect("heater init");
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    assert_eq!(
        eq.core.hvac.runtime.last_speed_index, 0,
        "a fresh TwoSpeedTime cycle must start on the low stage"
    );
    eq.step(&env, Duration::from_secs(60), &mut make_ports())
        .expect("step");

    let mut escalated = false;
    for minute in 1..=6 {
        env.current_time += chrono::Duration::seconds(60);
        env.zones[0].temperature_c = 18.0 - 0.1 * minute as f64;
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut make_ports())
            .expect("step");
        if eq.core.hvac.runtime.last_speed_index == 1 {
            escalated = true;
            break;
        }
    }
    assert!(
        escalated,
        "TwoSpeedTime must still escalate after its 60 s dwell when the zone keeps cooling"
    );
}

#[test]
fn discrete_ideal_checkpoint_restores_instant_speed_frac_and_plf() {
    let env = warm_env(18.0, 900);
    let cfg = discrete_heating_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.25],
    );

    // Mid-bracket full-on restore: PLF must stay 1.0 and SPEED_FRAC must stay 0.5.
    let (mid_eq, mid_mode) = run_ideal_heating(&cfg, &env, 6_000.0, 900);
    assert_eq!(mid_mode, OperatingMode::HeatingHP);
    let pre = mid_eq.telemetry();
    assert_eq!(pre.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(pre.get(tk::SPEED_FRAC), Some(0.5));
    assert_eq!(pre.get(tk::PART_LOAD_FACTOR), Some(1.0));

    let blob = mid_eq.save_state().expect("save mid-bracket state");
    let mut restored = ASHPHeater::new(cfg.clone());
    restored.init(&cfg, &env).expect("restored init");
    restored
        .load_state(&blob)
        .expect("restore mid-bracket state");

    let post = restored.telemetry();
    assert_eq!(
        post.get(tk::SPEED_INDEX),
        Some(0.0),
        "restore-instant SPEED_INDEX must match saved bracket"
    );
    assert_eq!(
        post.get(tk::SPEED_FRAC),
        Some(0.5),
        "restore-instant SPEED_FRAC must match saved mid-bracket weight"
    );
    assert_eq!(
        post.get(tk::PART_LOAD_FACTOR),
        Some(1.0),
        "restore-instant PART_LOAD_FACTOR must match full-on discrete PLF 1.0"
    );

    // Below Stage 0 cycling restore: PLF must preserve the cycling value and SPEED_FRAC 0.0.
    let (low_eq, low_mode) = run_ideal_heating(&cfg, &env, 2_000.0, 900);
    assert_eq!(low_mode, OperatingMode::HeatingHP);
    let low_pre_plf = low_eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
    assert!((low_pre_plf - custom_plf_at(0.5)).abs() < 1e-12);

    let low_blob = low_eq.save_state().expect("save below-stage0 state");
    let mut low_restored = ASHPHeater::new(cfg.clone());
    low_restored.init(&cfg, &env).expect("low restored init");
    low_restored
        .load_state(&low_blob)
        .expect("restore below-stage0 state");
    let low_post = low_restored.telemetry();
    assert_eq!(low_post.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(low_post.get(tk::SPEED_FRAC), Some(0.0));
    assert!(
        (low_post.get(tk::PART_LOAD_FACTOR).unwrap() - low_pre_plf).abs() < 1e-12,
        "below-Stage-0 restore must preserve cycling PLF"
    );

    // Top-stage restore: SPEED_INDEX must be 1.0, SPEED_FRAC 0.0, and PLF 1.0.
    let (top_eq, top_mode) = run_ideal_heating(&cfg, &env, 10_000.0, 900);
    assert_eq!(top_mode, OperatingMode::HeatingHPAndER);
    let top_pre = top_eq.telemetry();
    assert_eq!(top_pre.get(tk::SPEED_INDEX), Some(1.0));
    assert_eq!(top_pre.get(tk::SPEED_FRAC), Some(0.0));
    assert_eq!(top_pre.get(tk::PART_LOAD_FACTOR), Some(1.0));

    let top_blob = top_eq.save_state().expect("save top-stage state");
    let mut top_restored = ASHPHeater::new(cfg.clone());
    top_restored.init(&cfg, &env).expect("top restored init");
    top_restored
        .load_state(&top_blob)
        .expect("restore top-stage state");
    let top_post = top_restored.telemetry();
    assert_eq!(
        top_post.get(tk::SPEED_INDEX),
        Some(1.0),
        "top-stage restore-instant SPEED_INDEX must match saved stage 1"
    );
    assert_eq!(
        top_post.get(tk::SPEED_FRAC),
        Some(0.0),
        "top-stage restore-instant SPEED_FRAC must match 0.0"
    );
    assert_eq!(
        top_post.get(tk::PART_LOAD_FACTOR),
        Some(1.0),
        "top-stage restore-instant PART_LOAD_FACTOR must match 1.0"
    );
}

#[test]
fn zero_capacity_limit_preview_and_predicate_agree_with_committed_backup_delivery() {
    let env = warm_env(18.0, 900);
    let backup_cfg = discrete_heating_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.25],
    );
    let mut eq = ASHPHeater::new(backup_cfg.clone());
    eq.init(&backup_cfg, &env).expect("heater init");
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .expect("zero compressor ceiling");
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .expect("ideal request");
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 4_000.0);
    let mode = eq.update_control(&env);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("step");
    let tel = eq.telemetry();
    assert_eq!(tel.get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(tel.get(tk::COMPRESSOR_KW), Some(0.0));
    assert!(
        tel.get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0) > 0.0,
        "backup-capable unit must deliver ER heat under a zero compressor ceiling"
    );
    assert_eq!(
        (preview, has_delivery, mode),
        (true, true, OperatingMode::HeatingER),
        "preview and delivery predicate must agree with committed backup delivery"
    );

    // Without backup capacity, a zero compressor ceiling delivers nothing and
    // preview, predicate, and commit all report off / no delivery.
    let no_backup_cfg = discrete_heating_config_with(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.33, 0.25],
        &identity_ratios(2),
        true,
        |typed| {
            typed.common.backup_capacity_w = Some(0.0);
        },
    );
    let mut no_backup_eq = ASHPHeater::new(no_backup_cfg.clone());
    no_backup_eq.init(&no_backup_cfg, &env).expect("init");
    no_backup_eq
        .apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .expect("zero ceiling");
    no_backup_eq
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 4_000.0,
            degraded: false,
        })
        .expect("ideal request");
    no_backup_eq.prepare_control(&env);
    let no_backup_preview = no_backup_eq.preview_hvac_call(&env);
    let no_backup_delivery = no_backup_eq.ideal_capacity_has_delivery(&env, 21.0, 4_000.0);
    let no_backup_mode = no_backup_eq.update_control(&env);
    no_backup_eq
        .step(&env, Duration::from_secs(900), &mut make_ports())
        .expect("step");
    assert_eq!(
        no_backup_eq.telemetry().get(tk::THERMAL_OUTPUT_W),
        Some(0.0)
    );
    assert_eq!(
        (no_backup_preview, no_backup_delivery, no_backup_mode),
        (false, false, OperatingMode::Off),
        "without backup, a zero compressor ceiling must deny delivery in preview and commit"
    );
}
